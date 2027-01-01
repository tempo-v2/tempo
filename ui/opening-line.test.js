import { trackMobileViewport } from "./src/mobile_viewport.js";
import assert from "node:assert/strict";
import { createRequire } from "node:module";
import { fileURLToPath } from "node:url";
import { test } from "node:test";
import { Chess } from "chess.js";
import { build } from "esbuild";
import { parseHTML } from "linkedom";
import { act, createElement } from "react";
import { createRoot } from "react-dom/client";
import { assertOpponentArrow, annotateMistake, installBoardGeometry, playBoardMove, pressBoardKey } from "./board-fixture.js";

const dataset = "italian";
const run = 7;
const day = "2026-12-03";

function italianCommands(title, miss, nudge, label) {
  const chess = new Chess();
  for (const move of ["e4", "e5", "Nf3", "Nc6", "Bc4", "Bc5"]) chess.move(move);
  const beforeReview = chess.fen();
  const reviewLegal = chess.moves({ verbose: true }).map(move => move.lan);
  for (const move of ["c3", "Nf6", "d4", "exd4"]) chess.move(move);
  const beforeTeach = chess.fen();
  const teachLegal = chess.moves({ verbose: true }).map(move => move.lan);
  chess.move("b4");
  const afterTeach = chess.fen();
  function card(fen, legal, opening) {
    const cardTitle = title(opening.revision);
    return {
      activity_mode: "opening_line", kind: "opening", result: null, editable: true,
      dataset, attempt: run, color: "white", study_day: day, fen, legal,
      summary_bucket: opening.index === 5 ? "new" : "reviews",
      ...(cardTitle === undefined ? {} : { title: cardTitle }),
      opening: { run, prompts: 6, ...(label ? { repertoire_label: label } : {}),
        assessment: null, feedback: null, ...opening },
    };
  }
  const initial = card(beforeReview, reviewLegal, {
    revision: 6, index: 3, phase: "prompt", role: "scheduled",
  });
  const reviewFeedback = {
    before: beforeReview, moves: ["c2c3", "g8f6"],
    correct: !miss, rating: miss ? "Again" : "Good", shown: miss ? "c2c3" : null,
  };
  const afterReview = new Chess(beforeReview);
  afterReview.move("c3");
  afterReview.move("Nf6");

  const steps = [];
  let revision = 6;
  if (nudge) steps.push([{ kind: "play", movement: "d2d4" }, card(beforeReview, reviewLegal, {
    revision: ++revision, index: 3, phase: "prompt", role: "scheduled", repertoire_nudge: true,
  })]);
  if (miss) steps.push([miss === "reveal" ? { kind: "reveal" } : { kind: "play", movement: "h2h3" }, card(beforeReview, reviewLegal, {
    revision: ++revision, index: 3, phase: "correction", role: null, guide: "c2c3",
    assessment: 21, feedback: { ...reviewFeedback, moves: [] },
  }), [21, "Again"]]);
  if (miss) {
    steps.push([{ kind: "play", movement: "c2c3" }, card(afterReview.fen(), [], {
      revision: ++revision, index: 3, phase: "complete", role: null,
      assessment: 21, feedback: reviewFeedback,
    })], [{ kind: "leave" }, null]);
    return { initial, steps };
  }
  steps.push([{ kind: "play", movement: "c2c3" }, card(afterReview.fen(), [], {
    revision: ++revision, index: 3, phase: "accepted", role: null,
    assessment: 21, feedback: reviewFeedback,
  }), miss ? null : [21, "Good"]]);
  // The next learner decision after c3 is contextual d4. It carries no grade.
  steps.push([{ kind: "advance" }, card(afterReview.fen(), afterReview.moves({ verbose: true }).map(move => move.lan), {
    revision: ++revision, index: 4, phase: "prompt", role: "recall",
  })]);
  steps.push([{ kind: "play", movement: "d2d4" }, card(beforeTeach, [], {
    revision: ++revision, index: 4, phase: "accepted", role: null,
    feedback: { before: afterReview.fen(), moves: ["d2d4", "e5d4"], correct: true, rating: null, shown: null },
  })]);
  steps.push([{ kind: "advance" }, card(beforeTeach, teachLegal, {
    revision: ++revision, index: 5, phase: "prompt", role: "teach", guide: "b2b4",
  })]);
  steps.push([{ kind: "play", movement: "b2b4" }, card(afterTeach, [], {
    revision: ++revision, index: 5, phase: "complete", role: null, assessment: 22,
    feedback: { before: beforeTeach, moves: ["b2b4"], correct: true, rating: "Good", shown: null },
  }), [22, "Good"]]);
  steps.push([{ kind: "leave" }, null]);
  return { initial, steps };
}

test("mounted Study delivers the same opening commands and effects for every title", { timeout: 90000 }, async t => {
  const uiDir = fileURLToPath(new URL(".", import.meta.url));
  const { outputFiles: [bundle] } = await build({
    stdin: { contents: 'export { Study } from "./src/study.jsx"; export { Notifications, ToastOutlet } from "./src/notifications.jsx";',
      resolveDir: uiDir },
    bundle: true, platform: "node", format: "cjs", external: ["react", "react-dom"],
    loader: { ".svg": "dataurl" }, write: false,
    plugins: [{
      name: "isolate Study journal persistence",
      setup(plugin) {
        plugin.onResolve({ filter: /^\.\/(answer-journal|puzzle-journal)\.js$/ },
          args => ({ path: args.path, namespace: "fixture" }));
        plugin.onLoad({ filter: /journal\.js$/, namespace: "fixture" }, args => ({
          resolveDir: uiDir,
          contents: args.path.includes("answer")
            ? `export * from "./src/answer-journal.js";
               export const importPredecessorAnswer = async () => {};
               export const nextSavedAnswer = async () => null;
               export const pendingCardAction = async () => null;
               export const nextOpeningAction = async (dataset, after, decision) => {
                 const entry = globalThis.openingJournal.pending;
                 if (entry?.intent.dataset !== dataset || after?.intent.revision >= entry?.intent.revision ||
                     (decision && (entry.intent.run !== decision.run || entry.intent.revision !== decision.revision))) return null;
                 return entry;
               };
               export const savedOpeningLeave = async () => {
                 if (globalThis.openingJournal.invalidate) globalThis.openingJournal.invalidate();
                 return globalThis.openingJournal.leave;
               };
               export const saveOpeningAction = entry => globalThis.openingJournal.save(entry);
               export const resolveOpeningAction = intent => globalThis.openingJournal.resolve(intent);
               export const hasPendingOpeningAction = async intent => {
                 const pending = globalThis.openingJournal.pending?.intent;
                 return !!pending && JSON.stringify(pending) === JSON.stringify(intent);
               };
               export const hasPendingOpeningLeave = async () => !!globalThis.openingJournal.pending;
               export const acknowledgeOpeningLeave = intent => globalThis.openingJournal.handoff(intent);
               export const hasOpeningLeave = async () => !!globalThis.openingJournal.leave;
               export const resolveOpeningLeave = async () => { globalThis.openingJournal.leave = null; };`
            : `export * from "./src/puzzle-journal.js";
               export const nextPuzzleCommand = async () => null;`,
        }));
      },
    }],
  });
  const { document, window } = parseHTML("<html><body><main></main></body></html>");
  t.after(installBoardGeometry(window));
  let desktop = true;
  window.matchMedia = () => ({ matches: desktop });
  window.HTMLElement.prototype.showModal = function () { this.open = true; this.setAttribute("open", ""); };
  window.HTMLElement.prototype.close = function () { this.open = false; this.removeAttribute("open"); };
  const noteJournal = new Map();
  const history = new Map();
  const storage = key => key === "tempo.study.lastAnalysis" ? history : noteJournal;
  const globals = {
    window, document, HTMLElement: window.HTMLElement, IS_REACT_ACT_ENVIRONMENT: true,
    requestAnimationFrame: callback => setTimeout(callback, 0), cancelAnimationFrame: clearTimeout,
    getComputedStyle: () => ({ getPropertyValue: () => "" }),
    ResizeObserver: class { observe() {} disconnect() {} },
    openingJournal: null, sessionStorage: {
      getItem: key => storage(key).get(key) ?? null,
      setItem: (key, value) => storage(key).set(key, value),
      removeItem: key => storage(key).delete(key),
    },
  };
  const previous = Object.fromEntries(Object.keys(globals).map(key => [key, globalThis[key]]));
  Object.assign(globalThis, globals);

  function assertNoActiveCount() {
    assert.equal(document.querySelector('.study-queue-summary [aria-current]'), null);
  }
  function button(name) {
    return [...document.querySelectorAll("button")].find(element => element.textContent === name);
  }
  function click(name) {
    assert.ok(button(name) && !button(name).disabled, name);
    button(name).dispatchEvent(new window.Event("click", { bubbles: true }));
  }
  function menuTrigger() { return document.querySelector('button[aria-label="Study actions"]'); }
  async function openMenu() {
    if (menuTrigger().getAttribute("aria-expanded") === "true") return;
    await act(async () => menuTrigger().click());
    assert.ok(document.querySelector("dialog[open]"));
  }
  async function clickAction(name) {
    await openMenu();
    assert.equal(button(name)?.closest("dialog"), document.querySelector("dialog[open]"), name);
    await act(async () => click(name));
  }
  function assertDepartedActions(other = []) {
    assert.ok(document.querySelector("dialog[open]"), "the accepted Leave preserves the open menu");
    for (const name of ["Bury", "Mark", "Edit", ...other]) {
      assert.equal(button(name)?.disabled, true, `${name} stays disabled after Leave was accepted`);
    }
    assert.equal(document.querySelector('[aria-label="Interactive chessboard"]').getAttribute("aria-disabled"), "true");
  }
  function assertQuietScreen() {
    const detail = document.querySelector(".study-detail");
    assert.equal(detail.lastElementChild, detail.querySelector(".study-context"));
    assert.doesNotMatch(detail.textContent, /Play as (White|Black)|Your move|Playing the line|Next opening move|Reveal shows|Looking for a game miss/);
  }
  async function until(predicate, label, ticks = 180) {
    for (let tick = 0; tick < ticks && !predicate(); tick += 1) {
      await act(() => new Promise(resolve => setTimeout(resolve, 10)));
    }
    assert.ok(predicate(), label);
  }
  async function move(uci) {
    const board = document.querySelector('[aria-label="Interactive chessboard"]');
    await until(() => board.getAttribute("aria-disabled") === "false", "opening board is interactive");
    await act(async () => playBoardMove(window, board, uci));
  }

  const armTimer = globalThis.setTimeout;
  let holdFocusRetry = false;
  let releaseFocusRetry;
  let completionTimers = 0;
  let successTimers = 0;
  let attemptDeadline;
  const attemptTimers = t.mock.method(globalThis, "setTimeout", (callback, delay, ...args) => {
    if (delay === 700) completionTimers += 1;
    if (delay === 1500) successTimers += 1;
    if (delay === 3000 || delay === 5000) {
      attemptDeadline = { delay, expire: () => callback(...args) };
    }
    if (holdFocusRetry && delay === 100) {
      const timer = armTimer(callback, 60_000, ...args);
      releaseFocusRetry = () => {
        clearTimeout(timer);
        callback(...args);
      };
      return timer;
    }
    return armTimer(callback, delay, ...args);
  });
  function loseDelivery(delay) {
    // attemptApi arms its deadline synchronously before fetch. Capture the
    // exact deadline so another request cannot replace it before body decoding.
    assert.equal(attemptDeadline?.delay, delay);
    const { expire } = attemptDeadline;
    return () => {
      queueMicrotask(expire);
      return new Promise(() => {});
    };
  }
  try {
    const titles = [() => "Italian opening", revision => revision === 6 ? "Before rename" : "After rename", () => undefined];
    for (const { miss, nudge, earlyLeave, interrupted, retained, edited, preparingAdvance, withheld, leaveAck } of [
      { withheld: true },
      {}, { miss: "reveal" }, { miss: "wrong" }, { nudge: true }, { earlyLeave: true },
      { interrupted: true }, { interrupted: true, leaveAck: true }, { interrupted: true, retained: true }, { edited: true }, { preparingAdvance: true }, { preparingAdvance: "reload" }, { preparingAdvance: "focus-change" },
    ]) {
      let baseline;
      for (const title of earlyLeave || edited || preparingAdvance ? titles.slice(0, 1) : titles) {
        desktop = title(6) !== undefined;
        const module = { exports: {} };
        new Function("require", "module", "exports", bundle.text)(createRequire(import.meta.url), module, module.exports);
        const { Study, Notifications, ToastOutlet } = module.exports;
        const label = title(6) ? "Italian repertoire" : null;
        const { initial: prompt, steps: lineSteps } = italianCommands(title, miss, nudge, label);
        const accepted = lineSteps[0][1];
        const changed = { ...accepted, fen: prompt.fen, opening: {
          ...accepted.opening, phase: "changed", revision: accepted.opening.revision + 1,
          feedback: null, assessment: null,
        } };
        const initial = retained || edited ? changed : prompt;
        const priorTimers = successTimers;
        const leave = [{ kind: "leave" }, null];
        const steps = earlyLeave || retained || edited ? [leave] : interrupted
          ? [lineSteps[0], [{ kind: "advance" }, changed], leave] : lineSteps;
        let current = initial;
        const trace = { commands: [], posted: [], next: [], saved: [], resolved: [], effects: [] };
        let notesReads = 0;
        const noteSaves = [];
        const delayedConflict = Promise.withResolvers();
        const conflictCase = miss === "wrong" && title(6) === "Italian opening";
        const probeMenu = !preparingAdvance && !edited && !miss && !nudge && !earlyLeave && !interrupted && title(6) === "Italian opening";
        const playReply = probeMenu ? Promise.withResolvers() : null;
        const leaveReply = probeMenu || earlyLeave ? Promise.withResolvers() : null;
        const nextReply = probeMenu ? Promise.withResolvers() : null;
        let lostReviewReceipt;
        let malformedAdvanceReceipt;
        let waitingAdvance;
        let preparingReplies = 0;
        const focusAdvanceReply = preparingAdvance === "focus-change" ? Promise.withResolvers() : null;
        let openingFocus = null;
        let lostOpeningReceipt;
        let retryOpeningReply;
        let firstCurrent = true;
        let editedReads = 0;
        globalThis.openingJournal = {
          pending: null,
          leave: null,
          async save(entry) {
            if (this.pending) assert.deepEqual(this.pending, entry, "the pending envelope is immutable");
            else {
              this.pending = structuredClone(entry);
              trace.saved.push(this.pending);
            }
            return { saved: this.pending, status: "pending" };
          },
          async resolve(intent) {
            assert.deepEqual(this.pending.intent, intent);
            this.pending = null;
            trace.resolved.push(intent);
          },
          async handoff(intent) {
            await this.resolve(intent);
            this.leave = intent;
            return true;
          },
        };
        const http = t.mock.method(globalThis, "fetch", async (path, options) => {
          const url = new URL(path, "http://tempo.test");
          switch (url.pathname) {
            case "/api/context": return Response.json({ dataset });
            case "/api/study":
              if (edited && trace.next.length) {
                editedReads += 1;
                if (editedReads <= 4) return Response.json({ code: "view_unavailable" }, { status: 503 });
                return Response.json({ ...prompt, attempt: run + 1, opening: { ...prompt.opening, run: run + 1 } });
              }
              if (retained && firstCurrent) {
                Object.defineProperty(document, "hidden", { value: true, configurable: true });
                firstCurrent = false;
              }
              return Response.json(current);
            case "/api/study/opening-focus": return Response.json({ focus: openingFocus });
            case "/api/study/opening-focus/availability": return Response.json({ request: openingFocus?.request, unseen: true });
            case "/api/study/opening-corrections": return Response.json({ state: "unavailable" });
            case "/api/study/counts":
              return Response.json({ dataset, day, reviews: 1, new: 1, captured: 0, games: 0, immediate: 0, preparing: false });
            case "/api/study/opening-label": return Response.json(label);
            case "/api/study/card-notes":
              notesReads += 1;
              return Response.json({ target: { version: 57 }, saved_notes: {
                notes: { explanation: "Saved opening note", annotation: "", shapes: [] },
              } });
            case "/api/study/mistake": {
              if (!options.body) {
                assert.equal(current.opening.phase, "correction");
                return Response.json(miss === "wrong" ? {movement: "h2h3", fen: current.fen,
                  revision: 0, note: { text: "", shapes: [] }} : null);
              }
              const command = JSON.parse(options.body);
              noteSaves.push(command);
              assert.equal(command.step.dataset, dataset);
              assert.equal(command.step.revision, 7);
              assert.match(command.request, /^[a-f0-9]{32}$/);
              if (noteSaves.length === 1) return new Response(null, {status: 413});
              assert.equal(command.note.text, "\0".repeat(4096));
              if (noteSaves.length === 2) return Response.json({
                request: command.request, status: "conflict", revision: 1, note: { text: "Invalid", shapes: [null] },
              });
              if (noteSaves.length === 3) return loseDelivery(5000)();
              if (conflictCase) return delayedConflict.promise;
              return Response.json({request: command.request, revision: 1});
            }
            case "/api/study/game-departure": return Response.json(null);
            case "/api/study/next": {
              const next = JSON.parse(options.body);
              assert.deepEqual(next, { dataset, after: null });
              trace.next.push(next);
              if (edited) return Response.json({ code: "stale_dataset" }, { status: 409 });
              if (trace.next.length === 1) {
                // The timeout rejects delivery. Only physical settlement permits the retry.
                assert.equal(attemptDeadline?.delay, 3000);
                const { expire } = attemptDeadline;
                return new Promise((_, reject) => {
                  options.signal.addEventListener("abort", () => reject(options.signal.reason), { once: true });
                  queueMicrotask(expire);
                });
              }
              if (nextReply) await nextReply.promise;
              return Response.json(interrupted ? {
                ...prompt, attempt: run + 1, opening: { ...prompt.opening, run: run + 1 },
              } : null);
            }
            case "/api/study/opening-line": {
              const intent = JSON.parse(options.body);
              assert.deepEqual(intent, globalThis.openingJournal.pending.intent);
              trace.posted.push(intent);
              if (withheld) {
                current = { ...prompt, attempt: run + 1, opening: { ...prompt.opening, run: run + 1 } };
                return Response.json({ dataset, run: intent.run, revision: intent.revision,
                  accepted: true, code: "opening_answer_withheld" });
              }
              if (lostOpeningReceipt?.revision === intent.revision) {
                assert.deepEqual(intent, trace.commands.at(-1), "recover the exact interrupted command");
                const receipt = lostOpeningReceipt;
                lostOpeningReceipt = null;
                await retryOpeningReply.promise;
                if (leaveAck && intent.action.kind === "leave") {
                  return Response.json({ dataset, run, revision: intent.revision, accepted: true, code: "view_unavailable" });
                }
                return Response.json(receipt);
              }
              if (lostReviewReceipt?.revision === intent.revision) {
                assert.deepEqual(intent, trace.commands[0], "recover the original unanswered delivery");
                return Response.json(lostReviewReceipt);
              }
              if (malformedAdvanceReceipt?.revision === intent.revision) {
                return Response.json(malformedAdvanceReceipt);
              }
              const [expected, view, effect] = steps[trace.commands.length];
              const action = expected.kind === "play" ? { ...expected, repertoire_retry: true } : expected;
              assert.deepEqual(intent, { dataset, run, revision: current.opening.revision, action });
              if (preparingAdvance && action.kind === "advance" &&
                  preparingReplies < (preparingAdvance === "reload" ? 2 : 1)) {
                if (waitingAdvance) assert.deepEqual(intent, waitingAdvance, "reload replays the pending Advance");
                else waitingAdvance = intent;
                preparingReplies += 1;
                if (focusAdvanceReply) await focusAdvanceReply.promise;
                return Response.json({ code: "study_preparing", error: "Preparing Study" }, { status: 503 });
              }
              if (waitingAdvance?.revision === intent.revision) {
                assert.deepEqual(intent, waitingAdvance, "the same immutable Advance is retried");
              }
              trace.commands.push(intent);
              if (effect) trace.effects.push(effect);
              current = view;
              const receipt = { ...intent, view };
              if (interrupted && (action.kind === "advance" || action.kind === "leave")) {
                lostOpeningReceipt = receipt;
                return { ok: true, json: loseDelivery(5000) };
              }
              if ((miss && intent.revision === prompt.opening.revision) || (nudge && view?.opening.repertoire_nudge)) {
                lostReviewReceipt = receipt;
                return { ok: true, json: loseDelivery(5000) };
              }
              if (nudge && action.kind === "advance" && !malformedAdvanceReceipt) {
                malformedAdvanceReceipt = receipt;
                return Response.json({ ...receipt, view: {
                  ...view, opening: { ...view.opening, repertoire_nudge: true },
                } });
              }
              if (playReply && intent.revision === initial.opening.revision) await playReply.promise;
              if (leaveReply && action.kind === "leave") await leaveReply.promise;
              return Response.json(receipt);
            }
            default:
              if (url.pathname.startsWith("/api/study/notes/")) {
                return Response.json({ code: "note_missing" }, { status: 404 });
              }
              if (url.pathname.startsWith("/api/study/opening-handoff")) return Response.json(true);
              assert.fail("Unexpected Study request " + path);
          }
        });
        const root = createRoot(document.querySelector("main"));
        try {
          const sounds = { play() {}, cancel() {} };
          let mountKey = 0;
          const render = (overlayOpen = false) => root.render(createElement(Notifications, null,
            createElement(Study, { key: mountKey, sounds, overlayOpen, openingEdited: edited ? { dataset } : undefined, playbackDelayMs: 0, onEditCard: () => assert.fail("unexpected editor") }),
            createElement(ToastOutlet, { surface: "page" })));
          await act(async () => render());
          if (edited) {
            await until(() => button("Retry next card"), "the edited opening handed off its accepted Leave");
            assert.deepEqual(trace.resolved, trace.posted);
            assert.deepEqual(trace.posted.map(intent => intent.action.kind), ["leave"]);
            await act(async () => button("Retry next card").click());
            await until(() => button("Retry"), "Current exhausted its read budget", 450);
            assert.equal(editedReads, 4);
            assert.equal(document.querySelector(".board-display"), null);
            assert.ok(document.querySelector(".study-board-wait").contains(button("Retry")));
            await act(async () => button("Retry").click());
            await until(() => button("Reveal answer"), "manual recovery adopted the authoritative successor");
            assert.equal(editedReads, 5);
            assert.equal(trace.next.length, 1);
            assert.equal(trace.posted.length, 1);
            assert.deepEqual(trace.effects, []);
            continue;
          }
          await until(() => retained ? !!document.querySelector(".board-display") : button("Reveal answer") &&
            document.querySelector(".study-queue-summary").textContent.includes("1 review"),
          "opening board and aggregate counts arrive");
          assertQuietScreen();
          assertNoActiveCount();
          if (withheld) {
            await clickAction("Reveal answer");
            await until(() => trace.resolved.length && !globalThis.openingJournal.pending &&
              document.querySelector('[aria-label="Interactive chessboard"]')?.getAttribute("aria-disabled") === "false",
            "withheld Reveal settles its journal and refreshes Current");
            assert.deepEqual(trace.posted.map(intent => intent.action.kind), ["reveal"]);
            assert.deepEqual(trace.resolved, trace.posted);
            assert.deepEqual(trace.next, []);
            assert.equal(button("Retry"), undefined);
            continue;
          }
          if (interrupted) {
            if (!retained) {
              await move("c2c3");
              await until(() => button("Retry"), "the accepted Advance lost its response");
              assert.deepEqual(trace.posted.map(intent => intent.action.kind), ["play", "advance"]);
              assert.deepEqual(trace.effects, [[21, "Good"]]);
              retryOpeningReply = Promise.withResolvers();
              await clickAction("Retry");
              await openMenu();
              await act(async () => retryOpeningReply.resolve());
              await until(() => trace.resolved.length === 2, "Advance is recovered with actions open");
              assert.ok(document.querySelector("dialog[open]"));
              assert.equal(button("Next card"), undefined);
              assert.doesNotMatch(document.querySelector("main").textContent, /Opening work changed/);
              assert.deepEqual(trace.posted.map(intent => intent.action.kind), ["play", "advance", "advance"]);
              await act(async () => document.querySelector('button[aria-label="Close actions"]').click());
            } else {
              assert.deepEqual(trace.posted, [], "a hidden retained interruption cannot send Leave");
              await act(async () => render(true));
              await act(async () => {
                delete document.hidden;
                document.dispatchEvent(new window.Event("visibilitychange"));
              });
              assert.deepEqual(trace.posted, [], "an overlay still holds the now-visible interruption");
              Object.defineProperty(document, "hidden", { value: true, configurable: true });
              await act(async () => render());
              await act(async () => {
                delete document.hidden;
                document.dispatchEvent(new window.Event("visibilitychange"));
              });
            }
            await until(() => button("Retry"), "automatic Leave was accepted but its response was lost");
            assert.equal(trace.posted.at(-1).action.kind, "leave");
            assert.equal(trace.next.length, 0, "Next waits for the exact Leave receipt");
            retryOpeningReply = Promise.withResolvers();
            await clickAction("Retry");
            await openMenu();
            await act(async () => retryOpeningReply.resolve());
            await until(() => globalThis.openingJournal.leave, "the original Leave was acknowledged");
            assert.deepEqual(globalThis.openingJournal.leave, trace.posted.at(-1));
            assert.equal(trace.resolved.filter(i => i.action.kind === "leave").length, 1);
            assert.equal(globalThis.openingJournal.pending, null);
            assert.equal(trace.next.length, 0, "accepted Leave holds Next while the menu is open");
            assert.deepEqual(trace.posted.at(-1), trace.posted.at(-2));
            await act(async () => document.querySelector('button[aria-label="Close actions"]').click());
            await until(() => document.querySelector("main").textContent.includes("Reconnecting to Study"), "interrupted Next reconnects automatically");
            const beforeNextRetry = trace.posted.length;
            await until(() => button("Reveal answer") && !globalThis.openingJournal.leave,
              "the successor arrives without a separate opening Next card action");
            assert.equal(trace.next.length, 2);
            assert.equal(trace.posted.length, beforeNextRetry);
            assert.deepEqual(trace.effects, retained ? [] : [[21, "Good"]]);
            if (baseline) assert.deepEqual(trace, baseline);
            else baseline = trace;
            continue;
          }
          assert.equal(menuTrigger().closest(".floating-actions").getAttribute("data-side"), "right");
          const board = document.querySelector(".board-display");
          await act(async () => {
            pressBoardKey(window, board, "ArrowLeft", { shiftKey: true });
            pressBoardKey(window, board, "ArrowRight");
            pressBoardKey(window, board, "Enter");
            pressBoardKey(window, board, "f");
          });
          assert.equal(board.dataset.fen, initial.fen);
          assert.equal(board.dataset.orientation, "black");
          assert.deepEqual(trace.posted, []);
          await act(async () => pressBoardKey(window, board, "f"));
          if (earlyLeave) {
            await clickAction("Leave line");
            await until(() => trace.posted.length === 1, "manual Leave is in flight");
            await openMenu();
            await act(async () => leaveReply.resolve());
            await until(() => globalThis.openingJournal.leave, "the blind prompt's Leave settles with the menu open");
            assertDepartedActions(["Reveal answer", "Leave line"]);
            assert.equal(trace.next.length, 0);
            assert.deepEqual(trace.effects, []);
            await act(async () => document.querySelector('button[aria-label="Close actions"]').click());
            await until(() => trace.next.length === 2, "manual Leave leads to automatic Next-only recovery");
            assert.equal(trace.posted.length, 1);
            continue;
          }
          if (miss) {
            if (miss === "reveal") await clickAction("Reveal answer");
            else await move("h2h3");
            await until(() => button("Retry"), "uncertain answer can recover");
            assert.equal(trace.next.length, 0);
            assert.ok(menuTrigger().hasAttribute("aria-describedby"));
            assert.match(document.querySelector("main").textContent, /outcome is unknown/);
            await clickAction("Retry");
            await until(() => document.querySelector("main").textContent.includes("Correct the move: c3") || trace.posted.length > 2, "the correction is available");
            assert.equal(trace.posted.length, 2, "the browser must wait for the learner's correction");
            assert.equal(trace.next.length, 0);
            assert.equal(button("Leave line"), undefined);
            assert.match(document.querySelector("main").textContent, /Correct the move: c3/);
            assert.equal(document.querySelector(".learning-feedback")?.getAttribute("aria-label"), "Incorrect");
            if (miss === "wrong") {
              await until(() => button("Add note for h3"), "accepted Play exposes the note editor");
              await act(async () => click("Add note for h3"));
              let markings;
              if (desktop) await act(async () => { markings = annotateMistake(window); });
              const edit = value => act(async () => {
                const field = document.querySelector('[aria-label="Mistake note"] textarea');
                field.value = value;
                field.dispatchEvent(new window.Event("input", {bubbles: true}));
              });
              const dialog = document.querySelector("dialog.move-note[open]");
              if (desktop) {
                assert.equal(dialog, null, "desktop keeps the inline editor");
                assert.ok(document.querySelector('[aria-label="Mistake note"] fieldset textarea'));
              } else {
                assert.ok(dialog?.querySelector("textarea"));
                assert.ok(dialog.contains(button("Save")) && dialog.contains(button("Cancel")));
                assert.ok(dialog.querySelector(".note-preview .board-shell"));
                await edit("Watch the diagonal");
                const viewport = Object.assign(new window.EventTarget(), { scale: 1, height: 852, offsetTop: 0 });
                window.visualViewport = viewport;
                const stop = trackMobileViewport();
                const style = document.documentElement.style;
                try {
                  viewport.height = 215;
                  viewport.dispatchEvent(new window.Event("resize"));
                  assert.equal(style.getPropertyValue("--visible-height"), "215px");
                  viewport.offsetTop = 35;
                  viewport.dispatchEvent(new window.Event("scroll"));
                  assert.equal(style.getPropertyValue("--visible-top"), "35px");
                  await act(async () => dialog.querySelector(".note-preview > button").click());
                  assert.ok(dialog.querySelector("fieldset.drawing .note-preview .board-shell"));
                  assert.equal(dialog.querySelector(".note-preview .tempo-board-surface-overlay"), null,
                    "Core owns annotation input without an editor overlay");
                  await act(async () => { markings = annotateMistake(window); });
                  await act(async () => click("Write"));
                  assert.equal(dialog.querySelector("fieldset.drawing"), null);
                  assert.equal(dialog.querySelector("textarea").value, "Watch the diagonal");
                  assert.equal(trace.posted.length, 2);
                  assert.equal(trace.next.length, 0);
                  assert.equal(noteSaves.length, 0);
                  assert.equal(noteJournal.size, 0);
                } finally {
                  stop();
                  delete window.visualViewport;
                }
                viewport.dispatchEvent(new window.Event("resize"));
                viewport.dispatchEvent(new window.Event("scroll"));
                assert.ok(!style.getPropertyValue("--visible-height") && !style.getPropertyValue("--visible-top"));
              }
              await edit("é".repeat(2049));
              assert.ok(button("Save").disabled);
              await edit("\0".repeat(4096));
              await act(async () => click("Save"));
              assert.equal(noteJournal.size, 0, "a rejected oversized request releases the journal");
              assert.equal(button("Retry mistake note save"), undefined);
              await act(async () => click("Save"));
              assert.deepEqual(noteSaves[0].note.shapes, markings);
              assert.notEqual(noteSaves[0].request, noteSaves[1].request);
              await until(() => button("Retry mistake note save"), "the note delivery is uncertain");
              assert.equal(document.querySelector("dialog.move-note"), null, "pending delivery leaves Retry accessible");
              assert.equal(noteJournal.size, 1);
              assert.equal(document.querySelector('[aria-label="Mistake note conflict"]'), null);
              await act(async () => click("Retry mistake note save"));
              await until(() => button("Retry mistake note save"), "the lost note reply remains retryable");
              assert.ok(document.querySelector('[aria-label="Mistake note"] fieldset').hasAttribute("disabled"));
            }
            await openMenu();
            assert.equal(button("Play shown move"), undefined);
            await act(async () => document.querySelector('button[aria-label="Close actions"]').click());
            await move("c2c3");
            await until(() => !document.querySelector(".learning-feedback-wrong"), "the displayed correction settles");
            if (miss === "wrong") {
              assert.equal(button("Add note for h3"), undefined);
              await act(async () => click("Retry mistake note save"));
              assert.deepEqual(noteSaves.slice(1), [noteSaves[1], noteSaves[1], noteSaves[1]]);
              if (!conflictCase) assert.equal(noteJournal.size, 0);
            }
          } else {
            if (nudge) {
              await move("d2d4");
              const reminder = () => document.querySelector("main").textContent.includes(
                `You're studying ${label ?? "this repertoire"}. Try again.`);
              await until(() => button("Retry") || reminder(), "uncertain nudge can recover");
              if (!reminder()) await clickAction("Retry");
              await until(reminder,
                "the restored prompt shows a repertoire reminder");
              assert.equal(button("Play shown move"), undefined);
              assert.ok(button("Reveal answer"));
              assert.deepEqual(trace.effects, []);
            }
            await move("c2c3");
          }
          if (focusAdvanceReply) {
            await until(() => preparingReplies === 1, "Advance is in flight under the original Focus basis");
            openingFocus = { dataset, request: "replacement-focus", day,
              scope: { repertoire: "italian", color: "white", line: null }, remaining_slots: 1, paused: false };
            for (const hidden of [true, false]) {
              await act(async () => {
                document.hidden = hidden;
                document.dispatchEvent(new window.Event("visibilitychange"));
              });
            }
            await openMenu();
            await until(() => document.querySelector("dialog[open]")?.textContent.includes("Learning new moves from a repertoire"), "replacement Focus arrives before Preparing");
            await act(async () => document.querySelector('button[aria-label="Close actions"]').click());
            await act(async () => focusAdvanceReply.resolve());
            await act(() => new Promise(resolve => setTimeout(resolve, 450)));
            assert.deepEqual(trace.posted.map(intent => intent.action.kind), ["play", "advance"]);
            assert.deepEqual(trace.effects, [[21, "Good"]]);
            assert.deepEqual(globalThis.openingJournal.pending.intent, waitingAdvance);
            continue;
          }
          if (preparingAdvance === "reload") {
            await until(() => preparingReplies === 1 &&
              document.querySelector("main").textContent.includes("Preparing the next move"), "the first Advance is journaled and preparing");
            assert.deepEqual(globalThis.openingJournal.pending.intent, waitingAdvance);
            mountKey += 1;
            await act(async () => render());
            await until(() => preparingReplies === 2, "a fresh Study replays the pending Advance and gets Preparing");
          }
          if (playReply) {
            await until(() => trace.posted.length === 1, "the opening Play is in flight");
            await openMenu();
            await act(async () => playReply.resolve());
            await until(() => trace.resolved.length === 1 && !button("Reveal answer"),
              "the updated opening revision is mounted while the menu is open");
            assert.ok(document.querySelector("dialog[open]"), "a receipt in the same opening run keeps the dialog open");
            assert.deepEqual(trace.posted.map(intent => intent.action.kind), ["play"]);
            await act(async () => document.querySelector('button[aria-label="Close actions"]').click());
          }
          if (nudge) {
            await until(() => button("Retry"), "Advance cannot report a repertoire nudge");
            assert.doesNotMatch(document.querySelector("main").textContent, /That move belongs to another repertoire/);
            await clickAction("Retry");
          }
          if (!miss) {
            await until(() => current?.opening.role === "recall" && button("Reveal answer"), "d4 remains a blind recall");
            assert.doesNotMatch(document.querySelector("main").textContent, /Play b4/);
            await act(() => new Promise(resolve => requestAnimationFrame(resolve)));
            assertOpponentArrow(document.querySelector(".board-display"), "g8f6");
            assertNoActiveCount();
            await move("d2d4");
            await until(() => current?.opening.role === "teach" && !button("Reveal answer"), "b4 is taught in the same run");
            assert.equal(button("Reveal answer"), undefined);
            await until(() => document.querySelector(".board-display")?.dataset.fen === current.fen, "opponent capture is displayed");
            await act(() => new Promise(resolve => requestAnimationFrame(resolve)));
            assertOpponentArrow(document.querySelector(".board-display"), "e5d4");
            assertQuietScreen();
            assert.equal(notesReads, 0, "saved notes stay unloaded until requested in the menu");
            await openMenu();
            await until(() => document.querySelector("dialog[open]")?.textContent.includes("Saved opening note"),
              "the actions menu shows the saved note");
            assert.match(document.querySelector(".study-context").textContent, /Play b4/);
            assert.equal(notesReads, 1);
            await act(async () => document.querySelector('button[aria-label="Close actions"]').click());
            assertNoActiveCount();
            await move("b2b4");
            await until(() => successTimers > priorTimers && !document.querySelector(".learning-feedback"),
              "a clean opening waits for the 1500 ms success timer after the cue fades");
            assert.equal(button("Next card"), undefined);
            assert.equal(trace.commands.at(-1).action.kind, "play");
            assert.equal(successTimers, priorTimers + 1, "only terminal success starts the timer");
          } else {
            await until(() => button("Next card") && !button("Next card").disabled, "corrected line waits for Next");
            assert.equal(successTimers, priorTimers, "a correction does not arm a success timer");
            assert.equal(trace.commands.at(-1).action.kind, "play");
            await act(async () => click("Next card"));
          }
          if (leaveReply) {
            await until(() => trace.commands.at(-1)?.action.kind === "leave", "final glide sends Leave");
            await openMenu();
            await act(async () => leaveReply.resolve());
            await until(() => globalThis.openingJournal.leave, "Leave settles while the menu is open");
            assertDepartedActions();
            assert.equal(notesReads, 1, "the departed opening result starts no new card note reads");
            assert.equal(trace.next.length, 0, "a settled Leave cannot select while the menu is open");
            await act(async () => document.querySelector('button[aria-label="Close actions"]').click());
          }
          await until(() => trace.next.length === 1 && document.querySelector("main").textContent.includes("Reconnecting to Study"),
            "accepted Teach and Leave lead to the interrupted Next");
          assert.equal(button("Retry next card"), undefined);
          assert.equal(trace.commands.length, steps.length);
          assert.ok(completionTimers > 0, "opening completion has a feedback timer");
          assert.doesNotMatch(document.querySelector("main").textContent, /Opening review complete|Practiced b4/);
          assert.equal(globalThis.openingJournal.pending, null);
          assert.deepEqual(trace.effects, miss ? [[21, "Again"]] : [[21, "Good"], [22, "Good"]]);
          assert.deepEqual(trace.resolved, trace.commands);
          assert.deepEqual(trace.saved.map(entry => entry.intent), trace.commands);
          const deliveries = trace.commands.flatMap((intent, index) =>
            waitingAdvance?.revision === intent.revision
              ? Array.from({ length: preparingReplies + 1 }, () => intent)
              : (index === 0 && (miss || nudge)) || malformedAdvanceReceipt?.revision === intent.revision
                ? [intent, intent] : [intent]);
          assert.deepEqual(trace.posted, deliveries);
          const beforeNextRetry = trace.posted.length;
          if (nextReply) {
            await until(() => trace.next.length === 2, "the retried Next is in flight");
            await openMenu();
            assertDepartedActions();
            await act(async () => nextReply.resolve());
            await until(() => !document.querySelector("dialog[open]"), "leaving the opening exercise dismisses the menu");
          }
          await until(() => trace.next.length === 2 && !globalThis.openingJournal.leave,
            "retry Next and finish the opening handoff");
          assert.equal(trace.posted.length, beforeNextRetry, "known answers and Leave are never resent for a failed Next");
          assertNoActiveCount();
          if (baseline) assert.deepEqual(trace, baseline);
          else baseline = structuredClone(trace);
          if (conflictCase) {
            await act(async () => delayedConflict.resolve(Response.json({
              request: noteSaves[1].request, status: "conflict", revision: 3,
              note: {text: "Saved explanation", shapes: [["c3", "d4"]]},
            })));
            assert.equal(noteJournal.size, 1, "the rejected draft survives the exercise");
            assert.equal(button("Retry mistake note save"), undefined);
            current = { ...prompt, attempt: run + 1, opening: { ...prompt.opening, run: run + 1 } };
            mountKey += 1;
            await act(async () => render());
            await until(() => button("Reveal answer"), "the next blind exercise is visible");
            assert.equal(button("Review note conflict"), undefined);
            assert.doesNotMatch(document.body.textContent, /Saved explanation/);
            assert.equal(noteJournal.size, 1);
            current = null;
            mountKey += 1;
            await act(async () => render());
            await until(() => button("Review note conflict"), "the reloaded Study offers comparison");
            await act(async () => click("Review note conflict"));
            const comparison = document.querySelector('[aria-label="Mistake note conflict"]');
            assert.match(comparison.textContent, /Saved explanation/);
            assert.match(comparison.textContent, /c3 → d4/);
            assert.ok(comparison.textContent.includes(noteSaves[1].note.text));
            await act(async () => click("Dismiss note conflict"));
            assert.equal(noteJournal.size, 0);
          }
        } finally {
          if (retained) delete document.hidden;
          focusAdvanceReply?.resolve();
          retryOpeningReply?.resolve();
          playReply?.resolve();
          leaveReply?.resolve();
          nextReply?.resolve();
          await act(async () => root.unmount());
          http.mock.restore();
        }
      }
    }
    desktop = true;
    for (const [bucket, captured, games, immediate, expected] of [
      ["immediate", { at_least: 10_000 }, 0, { at_least: 10_000 }, "10,000+ captured puzzles · 0 game puzzles"],
      ["immediate", 0, { at_least: 10_000 }, { at_least: 10_000 }, "0 captured puzzles · 10,000+ game puzzles"],
      ["immediate", 0, 0, 0, "0 captured puzzles · 0 game puzzles"],
      ["immediate", null, null, null, null],
      [undefined, 1, 1, 2, "1 captured puzzle · 1 game puzzle"],
      ["unrecognized", 1, 1, 2, "1 captured puzzle · 1 game puzzle"],
    ]) {
      const module = { exports: {} };
      new Function("require", "module", "exports", bundle.text)(createRequire(import.meta.url), module, module.exports);
      const { Study, Notifications } = module.exports;
      globalThis.openingJournal = { pending: null, leave: null };
      const chess = new Chess();
      const card = {
        dataset, attempt: 17, kind: "tactic", activity_mode: "single_answer", color: "white",
        fen: chess.fen(), legal: chess.moves({ verbose: true }).map(move => move.lan), result: null,
        summary_bucket: bucket,
      };
      const http = t.mock.method(globalThis, "fetch", async (path, options) => {
        assert.ok(!options?.method || options.method === "GET", "the count indicator issues no command");
        switch (new URL(path, "http://tempo.test").pathname) {
          case "/api/study": return Response.json(card);
          case "/api/study/opening-corrections": return Response.json({ state: "unavailable" });
          case "/api/study/counts": return immediate === null
            ? Response.json({}, { status: 503 })
            : Response.json({ dataset, day, reviews: 1, new: 0, captured, games, immediate, preparing: false });
          case "/api/study/card-notes": return Response.json(null);
          default: assert.fail("Unexpected Study request " + path);
        }
      });
      const root = createRoot(document.querySelector("main"));
      try {
        const sounds = { play() {}, cancel() {} };
        await act(async () => root.render(createElement(Notifications, null,
          createElement(Study, { sounds, playbackDelayMs: 0 }))));
        await until(() => button("Reveal answer") && (immediate === null ||
          document.querySelector(".study-queue-summary").textContent.includes("0 new")), "tactic and available counts arrive");
        assertNoActiveCount();
        const summary = document.querySelector(".study-queue-summary").textContent;
        if (expected) assert.ok(summary.includes(expected), summary);
        else assert.doesNotMatch(summary, /captured puzzles|game puzzles/);
      } finally {
        await act(async () => root.unmount());
        http.mock.restore();
      }
    }
    const module = { exports: {} };
    new Function("require", "module", "exports", bundle.text)(createRequire(import.meta.url), module, module.exports);
    const { Study, Notifications } = module.exports;
    globalThis.openingJournal = { pending: null, leave: null };
    const chess = new Chess();
    const accepted = {
      dataset, attempt: 19, kind: "tactic", activity_mode: "single_answer", color: "white",
      fen: chess.fen(), legal: chess.moves({ verbose: true }).map(move => move.lan),
      result: { rating: "Good", answers: ["e2e4"], display_move: "e2e4" }, title: "Completed tactic",
    };
    let deliveries = 0;
    let deferFirstNext = null;
    let preparingDeliveries = 1;
    let replacement = false;
    let focus = null;
    let observedNextScopes = [];
    let focusStops = 0;
    let delayFocus;
    const http = t.mock.method(globalThis, "fetch", async (path, options) => {
      switch (new URL(path, "http://tempo.test").pathname) {
        case "/api/context": return Response.json({ dataset });
        case "/api/study/opening-focus": {
          if (options?.method === "POST") {
            assert.deepEqual(JSON.parse(options.body), { action: "stop", request: focus.request, dataset });
            const request = focus.request;
            focusStops += 1;
            focus = null;
            return Response.json({ request, active: false });
          }
          if (delayFocus) await delayFocus.promise;
          return Response.json({ focus });
        }
        case "/api/study/opening-focus/availability": return Response.json({ request: focus?.request, unseen: true });
        case "/api/study": return Response.json(replacement
          ? { ...accepted, dataset: "replacement", attempt: 21, result: null }
          : holdFocusRetry ? { ...accepted, result: { ...accepted.result, rating: "Again" } } : accepted);
        case "/api/study/opening-corrections": return Response.json({ state: "unavailable" });
        case "/api/study/counts":
          return Response.json({ dataset, day, reviews: 1, new: 0, captured: 0, games: 0, immediate: 0, preparing: deliveries <= preparingDeliveries });
        case "/api/study/card-notes": return Response.json(null);
        case "/api/study/notes/19/address": return Response.json({ game: "game", ply: 1 });
        case "/api/study/notes/19": return Response.json({ game: "game", ply: 1, revision: 0, text: "" });
        case "/api/study/next":
          assert.deepEqual(JSON.parse(options.body), { dataset, after: accepted.attempt });
          deliveries += 1;
          observedNextScopes.push(focus?.request ?? null);
          if (deferFirstNext && deliveries === 1) await deferFirstNext.promise;
          if (deliveries <= preparingDeliveries) {
            return Response.json({ code: "study_preparing", error: "Preparing Study" }, { status: 503 });
          }
          return Response.json({ ...accepted, attempt: 20, result: null, title: "Next tactic" });
        default: assert.fail("Unexpected Study request " + path);
      }
    });
    const root = createRoot(document.querySelector("main"));
    try {
      const sounds = { play() {}, cancel() {} };
      const main = document.querySelector("main");
      const render = (key, overlayOpen = false) => root.render(createElement(Notifications, null,
        createElement(Study, { key, sounds, overlayOpen })));
      const noPreparationRetry = () => {
        assert.equal(button("Retry next card"), undefined);
        assert.doesNotMatch(main.textContent, /Preparing Study|Preparing today’s study cards/);
      };

      deferFirstNext = Promise.withResolvers();
      await act(async () => render("ready"));
      await until(() => deliveries === 1, "first automatic Next is in flight");
      await act(async () => render("ready", true));
      await act(async () => deferFirstNext.resolve());
      await act(() => new Promise(resolve => setTimeout(resolve, 350)));
      assert.equal(deliveries, 1, "Next stays paused while an overlay covers Study");
      assert.match(main.textContent, /Good/);
      noPreparationRetry();
      await act(async () => render("ready"));
      await until(() => button("Reveal answer"), "the retry continues after the overlay closes");
      assert.equal(deliveries, 2);

      deliveries = 0;
      preparingDeliveries = 4;
      deferFirstNext = null;
      await act(async () => render("unavailable"));
      await until(() => deliveries === 4, "three failed retries keep the accepted result", 350);
      assert.equal(button("Retry next card"), undefined);
      assert.match(main.textContent, /Good/);
      assert.doesNotMatch(main.textContent, /No study cards/);
      await until(() => button("Reveal answer"), "automatic recovery sends only the same Next", 350);
      assert.equal(deliveries, 5);

      deliveries = 0;
      deferFirstNext = Promise.withResolvers();
      await act(async () => render("expiry"));
      await until(() => deliveries === 1, "first automatic Next is in flight");
      await act(async () => render("expiry", true));
      await act(async () => deferFirstNext.resolve());
      await act(() => new Promise(resolve => setTimeout(resolve, 350)));
      assert.equal(deliveries, 1, "covered Study sends no retry");
      preparingDeliveries = 1;
      await act(async () => render("expiry"));
      await until(() => button("Reveal answer"), "uncovering resumes the same recovery");
      assert.equal(deliveries, 2);

      deliveries = 0;
      deferFirstNext = null;
      await act(async () => render("dataset-change"));
      await until(() => deliveries === 1, "old dataset Next was attempted");
      globalThis.openingJournal.invalidate = () => {
        delete globalThis.openingJournal.invalidate;
        replacement = true;
        throw Object.assign(new Error("The dataset changed"), { code: "stale_dataset" });
      };
      await act(async () => window.dispatchEvent(new window.Event("focus")));
      await until(() => button("Reveal answer"), "command recovery refreshes Study on dataset change");
      await act(() => new Promise(resolve => setTimeout(resolve, 400)));
      assert.equal(deliveries, 1, "the old Next is retired when its dataset is invalidated");

      // A freshly accepted launch reaches the client before its status read.
      replacement = false;
      preparingDeliveries = 1;
      deliveries = 0;
      observedNextScopes = [];
      focus = { dataset, request: "just-started", day,
        scope: { repertoire: "italian", color: "white", line: "selected" }, remaining_slots: 1, paused: false };
      delayFocus = Promise.withResolvers();
      await act(async () => root.render(createElement(Notifications, null,
        createElement(Study, { key: "launched", sounds, openingFocusSelection: { dataset, focusRequest: focus.request } }))));
      await until(() => deliveries === 1, "Next arrives before the launch status");
      await act(async () => delayFocus.resolve());
      delayFocus = null;
      await until(() => button("Reveal answer"), "the same launch still retries Next automatically");
      assert.deepEqual(observedNextScopes, ["just-started", "just-started"]);

      for (const change of ["end", "peer"]) {
        replacement = false;
        holdFocusRetry = true;
        releaseFocusRetry = undefined;
        deliveries = 0;
        preparingDeliveries = 1;
        observedNextScopes = [];
        const originalFocus = { dataset, request: "original-focus", day,
          scope: { repertoire: "italian", color: "white", line: "selected" }, remaining_slots: 1, paused: false };
        focus = originalFocus;
        let now = performance.now();
        const clock = t.mock.method(performance, "now", () => now);
        try {
          await act(async () => render(change));
          await until(() => button("End focused study") && button("Next card"), "mounted Study restores persisted Focus");
          await act(async () => click("Next card"));
          await until(() => main.textContent.includes("Preparing the next card"), "the focused Next retry is pending");
          assert.deepEqual(observedNextScopes, [originalFocus.request]);
          assert.equal(typeof releaseFocusRetry, "function", "the original automatic retry was scheduled");
          const expireOriginalRetry = releaseFocusRetry;
          if (change === "end") {
            await act(async () => click("End focused study"));
            await until(() => focusStops === 1 && !button("End focused study"), "the Focus stop has settled");
          } else {
            focus = { ...originalFocus, request: "peer-focus", scope: { ...originalFocus.scope, line: null } };
            for (const hidden of [true, false]) {
              await act(async () => {
                document.hidden = hidden;
                document.dispatchEvent(new window.Event("visibilitychange"));
              });
            }
            await until(() => main.textContent.includes("Learning new moves from a repertoire"), "Study observes the peer's Focus");
          }
          // Exercise a timer whose callback was already queued when Focus changed.
          now += 350;
          await act(async () => expireOriginalRetry());
          assert.equal(deliveries, 1, "changed Focus retires the automatic retry in the same mount");
          assert.match(main.textContent, /Again/);
          await act(async () => click("Retry next card"));
          await until(() => button("Reveal answer"), "manual Next starts in the currently observed Focus");
          assert.deepEqual(observedNextScopes, [originalFocus.request, focus?.request ?? null]);
        } finally {
          holdFocusRetry = false;
          clock.mock.restore();
        }
      }
    } finally {
      await act(async () => root.unmount());
      http.mock.restore();
    }
  } finally {
    attemptTimers.mock.restore();
    for (const [key, value] of Object.entries(previous)) {
      if (value === undefined) delete globalThis[key];
      else globalThis[key] = value;
    }
  }
});


test("opening feedback only shows glyphs and game cues for a current settled decision", async t => {
  const uiDir = fileURLToPath(new URL(".", import.meta.url));
  const { outputFiles: [bundle] } = await build({
    stdin: {
      contents: 'export { MistakeSaveJournal } from "./src/mistake_note.jsx"; export { OpeningLineBoard, decodeOpeningLine } from "./src/opening_line.jsx"; export { Notifications, ToastOutlet } from "./src/notifications.jsx";',
      resolveDir: uiDir,
    },
    bundle: true, platform: "node", format: "cjs", external: ["react", "react-dom"],
    loader: { ".svg": "dataurl" }, write: false,
  });
  const { document, window } = parseHTML("<html><body><main></main></body></html>");
  window.matchMedia = () => ({ matches: true });
  window.HTMLElement.prototype.getBoundingClientRect = () => ({ left: 0, top: 0, width: 400, height: 400 });
  t.after(installBoardGeometry(window));
  const globals = {
    window, document, HTMLElement: window.HTMLElement, IS_REACT_ACT_ENVIRONMENT: true,
    requestAnimationFrame: callback => setTimeout(callback, 0), cancelAnimationFrame: clearTimeout,
    getComputedStyle: () => ({ getPropertyValue: () => "" }),
    ResizeObserver: class { observe() {} disconnect() {} },
  };
  const previous = Object.fromEntries(Object.keys(globals).map(key => [key, globalThis[key]]));
  Object.assign(globalThis, globals);

  const position = new Chess();
  const before = position.fen();
  position.move("e4");
  const retained = {
    activity_mode: "opening_line", kind: "opening", result: null,
    dataset, attempt: run, color: "white", fen: position.fen(), legal: [],
    opening: {
      run, revision: 4, index: 0, prompts: 2, phase: "accepted", role: null,
      assessment: null, repertoire_label: "Stale inline name",
      feedback: { before, moves: ["e2e4"], shown: null, correct: true, rating: null },
    },
  };
  const requests = [];
  const names = [];
  const commands = [];
  const glyphs = () => Response.json({ move: ["only_move"], played: ["white_better"] });
  const deferred = Promise.withResolvers();
  let deferFeedback = false;
  const signals = [];
  const noteReads = [];
  let poisonedNote;
  t.mock.method(globalThis, "fetch", async (path, { signal }) => {
    const url = new URL(path, "http://tempo.test");
    if (url.pathname === "/api/study/opening-label") {
      names.push(url.search);
      return Response.json("Italian repertoire");
    }
    requests.push(url.pathname + url.search);
    if (url.pathname === "/api/study/mistake") {
      if (poisonedNote) return Response.json(poisonedNote);
      noteReads.push(signal);
      return new Promise(resolve => signal.addEventListener("abort", resolve));
    }
    if (deferFeedback) {
      signals.push(signal);
      await deferred.promise;
    }
    if (url.pathname === `/api/move-glyphs/opening/${run}`) return glyphs();
    if (url.pathname === "/api/study/game-departure") {
      return Response.json({ movement: "d2d4", day });
    }
    assert.fail(`unexpected request: ${url}`);
  });

  try {
    const module = { exports: {} };
    new Function("require", "module", "exports", bundle.text)(createRequire(import.meta.url), module, module.exports);
    const { MistakeSaveJournal, OpeningLineBoard, decodeOpeningLine, Notifications, ToastOutlet } = module.exports;
    const board = props => createElement(Notifications, null,
      createElement(MistakeSaveJournal, { dataset }, createElement(OpeningLineBoard, props)), createElement(ToastOutlet, { surface: "page" }));
    for (const settled of [false, true]) {
      const root = createRoot(document.querySelector("main"));
      const view = structuredClone(retained);
      if (settled) view.opening.settled_feedback = true;
      const card = decodeOpeningLine(view, dataset);
      try {
        await act(async () => root.render(board({
          card, send: command => commands.push(command), playbackDelayMs: 0,
          sounds: { cancel() {}, play() {}, activation() {} },
        })));
        assert.equal(document.querySelector(".opening-repertoire-heading").textContent, "Italian repertoire");
        assert.deepEqual(names.splice(0), [`?dataset=${dataset}&run=${run}`]);
        if (!settled) {
          assert.deepEqual(requests, []);
          assert.equal(document.querySelector('[alt="Only move"]'), null);
        } else {
          assert.deepEqual(requests, [`/api/move-glyphs/opening/${run}?dataset=${dataset}&step=4`],
            "the accepted position can show a glyph, while the departure arrow belongs to an earlier position");
          assert.ok(document.querySelector('[alt="Only move"]'));
          assert.equal(document.querySelector('p.feedback'), null);
        }
      } finally {
        await act(async () => root.unmount());
      }
    }
    assert.deepEqual(commands, [{ kind: "advance" }, { kind: "advance" }]);

    // Fresh mount of a saved accepted decision and then a saved deeper prompt.
    // The final position is shown immediately, with its actual previous move.
    const resumedPosition = new Chess(retained.fen);
    resumedPosition.move("e5");
    const acceptedReply = structuredClone(retained);
    acceptedReply.fen = resumedPosition.fen();
    acceptedReply.opening.feedback.moves.push("e7e5");
    const promptReply = structuredClone(acceptedReply);
    promptReply.legal = resumedPosition.moves({ verbose: true }).map(move => move.lan);
    Object.assign(promptReply.opening, { phase: "prompt", role: "recall", index: 1,
      revision: 5, feedback: null, last_move: "e7e5" });
    const invalidatedReply = structuredClone(promptReply);
    invalidatedReply.legal = [];
    Object.assign(invalidatedReply.opening, { phase: "changed", role: null, revision: 6 });
    for (const reply of [acceptedReply, promptReply, invalidatedReply]) {
      const retainedRoot = createRoot(document.querySelector("main"));
      try {
        await act(async () => retainedRoot.render(board({
          card: decodeOpeningLine(reply, dataset), actionsOpen: true, playbackDelayMs: 100,
          send: () => assert.fail("retained display cannot submit a move"),
          sounds: { cancel() {}, play: () => assert.fail("retained display does not replay audio"), activation() {} },
        })));
        await act(() => new Promise(resolve => requestAnimationFrame(resolve)));
        const displayedBoard = document.querySelector(".board-display");
        assert.equal(displayedBoard.dataset.fen, resumedPosition.fen());
        assertOpponentArrow(displayedBoard, "e7e5");
      } finally {
        await act(async () => retainedRoot.unmount());
      }
    }


    const oldMiss = structuredClone(retained);
    oldMiss.opening.assessment = 21;
    Object.assign(oldMiss.opening.feedback, { correct: false, shown: "e2e4", rating: "Again" });
    const resumed = createRoot(document.querySelector("main"));
    try {
      await act(async () => resumed.render(board({
        card: decodeOpeningLine(oldMiss, dataset),
        send: command => commands.push(command),
        playbackDelayMs: 0,
        sounds: { cancel() {}, play() {}, activation() {} },
      })));
      await act(() => new Promise(resolve => setTimeout(resolve, 1600)));
      assert.deepEqual(commands.map(command => command.kind), ["advance", "advance"]);
      const next = [...document.querySelectorAll("button")].find(button => button.textContent === "Next card");
      assert.ok(next && !next.disabled);
      await act(async () => next.click());
      assert.deepEqual(commands.at(-1), { kind: "leave" },
        "an accepted predecessor correction waits for Next and hands off without advancing its line");
    } finally {
      await act(async () => resumed.unmount());
    }

    const view = structuredClone(retained);
    view.fen = before;
    view.legal = new Chess(before).moves({ verbose: true }).map(move => move.lan);
    Object.assign(view.opening, {
      phase: "correction", guide: "e2e4", settled_feedback: true, assessment: 21,
      feedback: { before, moves: [], correct: false, rating: "Again", shown: "e2e4" },
    });
    const card = decodeOpeningLine(view, dataset);
    const sounds = { cancel() {}, play() {}, activation() {} };
    const alternate = structuredClone(view);
    // A correct alternate on a non-target prefix has no assessment.
    alternate.opening.assessment = null;
    Object.assign(alternate.opening.feedback, { correct: true, rating: null });
    const alternateRoot = createRoot(document.querySelector("main"));
    try {
      await act(async () => alternateRoot.render(board({
        card: decodeOpeningLine(alternate, dataset), playbackDelayMs: 0, sounds,
        send: () => assert.fail("a guided return waits for the learner"),
      })));
      assert.match(document.querySelector("main").textContent, /Correct the move: e4/);
      assert.doesNotMatch(document.querySelector("main").textContent, /Marked for review/);
    } finally {
      await act(async () => alternateRoot.unmount());
    }

    const invalid = { text: "Bad", shapes: [null] };
    const valid = { text: "OK", shapes: [] };
    const address = { dataset, run, revision: 4 };
    const command = { request: "a".repeat(32), step: address, expected: 0, note: valid };
    const stored = [
      { ...command, note: invalid },
      { command, reply: { request: command.request, revision: 2, status: "conflict", note: invalid } },
      { ...command, step: { ...address, run: -1 } },
      { ...command, browse: { dataset } },
    ];
    const payload = { fen: before, movement: "d2d4", revision: 1, note: valid };
    const malformed = [
      { ...payload, note: invalid }, { ...payload, note: { ...valid, shapes: [["x7", null]] } },
      { ...payload, movement: "a1a8" }, { ...payload, fen: "broken" }, { ...payload, revision: -1 },
    ];
    const originalStorage = globalThis.sessionStorage;
    try {
      for (const item of [...stored, ...malformed]) {
        const poisoned = stored.includes(item);
        globalThis.sessionStorage = { getItem: () => poisoned ? JSON.stringify(item) : null };
        poisonedNote = poisoned ? payload : item;
        const mounted = createRoot(document.querySelector("main"));
        try {
          const submissions = [];
          await act(async () => mounted.render(board({ card, playbackDelayMs: 0, sounds,
            send: action => submissions.push(action) })));
          assert.match(document.body.textContent, /Correct the move: e4/);
          assert.match(document.body.textContent, poisoned ? /recovery is unavailable/ : /Mistake note unavailable/);
          assert.equal(document.querySelector('[aria-label="Mistake note conflict"]'), null);
          assert.deepEqual(submissions, []);
          if (item === malformed[0]) {
            const boardNode = document.querySelector('[aria-label="Interactive chessboard"]');
            await act(() => new Promise(resolve => setTimeout(resolve, 1000)));
            await act(async () => playBoardMove(window, boardNode, "e2e4"));
            await act(() => new Promise(resolve => setTimeout(resolve, 10)));
            assert.deepEqual(submissions, [{ kind: "play", movement: "e2e4", repertoire_retry: true }]);
          }
        } finally {
          await act(async () => mounted.unmount());
        }
      }
    } finally {
      globalThis.sessionStorage = originalStorage;
      poisonedNote = null;
    }

    const root = createRoot(document.querySelector("main"));
    const handoff = [];
    const render = (blocked, actionsOpen = true, overlay = false) => act(async () => root.render(board({
      card, blocked, send: action => handoff.push(action), playbackDelayMs: 0, sounds, actionsOpen, overlay,
    })));
    try {
      document.hidden = true;
      await render(false, false);
      assert.equal(noteReads.length, 0, "a hidden correction starts no note read");
      document.hidden = false;
      await act(async () => document.dispatchEvent(new window.Event("visibilitychange")));
      assert.equal(noteReads.length, 1);
      await render(false, false, true);
      assert.ok(noteReads[0].aborted, "covering Study cancels the pending note read");
      await render(false, false);
      assert.equal(noteReads.length, 2);
      document.hidden = true;
      await act(async () => document.dispatchEvent(new window.Event("visibilitychange")));
      assert.ok(noteReads[1].aborted);
      await render(false);
      document.hidden = false;
      await act(async () => document.dispatchEvent(new window.Event("visibilitychange")));
      assert.equal(noteReads.length, 2, "the actions menu still covers the note");
      assert.equal(document.querySelector(".ui-toast-message"), null, "the modal holds the page toast");
      await act(() => new Promise(resolve => requestAnimationFrame(resolve)));
      assert.equal(document.querySelectorAll(".cg-shapes g path[filter]").length, 2,
        "both the repertoire move and the game departure appear on the board");
      await render(true);
      deferFeedback = true;
      await render(false);
      assert.equal(signals.length, 2, "the current result starts one of each optional read");
      await render(false, false);
      assert.equal(document.querySelector(".learning-feedback")?.getAttribute("aria-label"), "Incorrect");
      assert.deepEqual(handoff, [], "feedback never plays the correction for the learner");
      assert.match(document.querySelector("main").textContent, /Correct the move: e4/);
      await render(true);
      assert.ok(signals.every(signal => signal.aborted), "an invalidated Study card cancels both reads");
      await act(async () => deferred.resolve());
      await act(() => new Promise(resolve => requestAnimationFrame(resolve)));
      assert.equal(document.querySelector('[alt="Only move"]'), null);
      assert.equal(document.querySelector('p.feedback'), null);
      assert.equal(document.querySelectorAll(".cg-shapes g path[filter]").length, 1, "the stale departure arrow is cleared");
      assert.equal(signals.length, 2, "the invalidated card does not start replacement reads");
    } finally {
      deferred.resolve();
      await act(async () => root.unmount());
    }
  } finally {
    Object.assign(globalThis, previous);
  }
});
