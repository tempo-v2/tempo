import assert from "node:assert/strict";
import { createRequire } from "node:module";
import { fileURLToPath } from "node:url";
import { test } from "node:test";
import { Chess } from "chess.js";
import { build } from "esbuild";
import { parseHTML } from "linkedom";
import { act, createElement } from "react";
import { createRoot } from "react-dom/client";
import { installBoardGeometry, playBoardMove, pressBoardKey } from "./board-fixture.js";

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
  if (miss) steps.push([{ kind: "reveal" }, card(beforeReview, reviewLegal, {
    revision: ++revision, index: 3, phase: "correction", role: null, guide: "c2c3",
    assessment: 21, feedback: { ...reviewFeedback, moves: [] },
  }), [21, "Again"]]);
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

test("mounted Study delivers the same opening commands and effects for every title", { timeout: 40000 }, async t => {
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
  const globals = {
    window, document, HTMLElement: window.HTMLElement, IS_REACT_ACT_ENVIRONMENT: true,
    requestAnimationFrame: callback => setTimeout(callback, 0), cancelAnimationFrame: clearTimeout,
    getComputedStyle: () => ({ getPropertyValue: () => "" }),
    ResizeObserver: class { observe() {} disconnect() {} },
    openingJournal: null, sessionStorage: { getItem: () => null },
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
  let completionTimers = 0;
  const attemptTimers = t.mock.method(globalThis, "setTimeout", (callback, delay, ...args) => {
    if (delay === 800) completionTimers += 1;
    return armTimer(callback, holdFocusRetry && delay === 100 ? 300 : delay === 3000 || delay === 5000 ? 25 : delay, ...args);
  });
  try {
    const titles = [() => "Italian opening", revision => revision === 6 ? "Before rename" : "After rename", () => undefined];
    for (const { miss, nudge, earlyLeave } of [{}, { miss: true }, { nudge: true }, { earlyLeave: true }]) {
      let baseline;
      for (const title of earlyLeave ? titles.slice(0, 1) : titles) {
        desktop = title(6) !== undefined;
        const module = { exports: {} };
        new Function("require", "module", "exports", bundle.text)(createRequire(import.meta.url), module, module.exports);
        const { Study, Notifications, ToastOutlet } = module.exports;
        const label = title(6) ? "Italian repertoire" : null;
        const { initial, steps: lineSteps } = italianCommands(title, miss, nudge, label);
        const steps = earlyLeave ? [[{ kind: "leave" }, null]] : lineSteps;
        let current = initial;
        const trace = { commands: [], posted: [], next: [], saved: [], resolved: [], effects: [] };
        let notesReads = 0;
        const probeMenu = !miss && !nudge && !earlyLeave && title(6) === "Italian opening";
        const playReply = probeMenu ? Promise.withResolvers() : null;
        const leaveReply = probeMenu || earlyLeave ? Promise.withResolvers() : null;
        const nextReply = probeMenu ? Promise.withResolvers() : null;
        let lostReviewReceipt;
        let malformedAdvanceReceipt;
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
            case "/api/study": return Response.json(current);
            case "/api/study/opening-corrections": return Response.json({ state: "unavailable" });
            case "/api/study/counts":
              return Response.json({ dataset, day, reviews: 1, new: 1, captured: 0, games: 0, immediate: 0, preparing: false });
            case "/api/study/opening-label": return Response.json(label);
            case "/api/study/card-notes":
              notesReads += 1;
              return Response.json({ target: { version: 57 }, saved_notes: {
                notes: { explanation: "Saved opening note", annotation: "", shapes: [] },
              } });
            case "/api/study/game-departure": return Response.json(null);
            case "/api/study/next": {
              const next = JSON.parse(options.body);
              assert.deepEqual(next, { dataset, after: null });
              trace.next.push(next);
              if (trace.next.length === 1) return new Promise(() => {});
              if (nextReply) await nextReply.promise;
              return Response.json(null);
            }
            case "/api/study/opening-line": {
              const intent = JSON.parse(options.body);
              assert.deepEqual(intent, globalThis.openingJournal.pending.intent);
              trace.posted.push(intent);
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
              trace.commands.push(intent);
              if (effect) trace.effects.push(effect);
              current = view;
              const receipt = { ...intent, view };
              if ((miss && action.kind === "reveal") || (nudge && view?.opening.repertoire_nudge)) {
                lostReviewReceipt = receipt;
                return { ok: true, json: () => new Promise(() => {}) };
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
          await act(async () => root.render(createElement(Notifications, null,
            createElement(Study, { sounds, playbackDelayMs: 0, onEditCard: () => assert.fail("unexpected editor") }),
            createElement(ToastOutlet, { surface: "page" }))));
          await until(() => button("Reveal answer") &&
            document.querySelector(".study-queue-summary").textContent.includes("1 review"),
          "blind c3 review and aggregate counts arrive");
          assertQuietScreen();
          assertNoActiveCount();
          assert.equal(menuTrigger().closest(".floating-actions").getAttribute("data-side"), desktop ? "right" : null);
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
            await until(() => button("Retry next card"), "manual Leave leads to Next-only recovery");
            assert.equal(trace.posted.length, 1);
            continue;
          }
          if (miss) {
            await clickAction("Reveal answer");
            await until(() => button("Retry") || button("Play shown move"), "uncertain answer can recover");
            assert.equal(trace.next.length, 0);
            if (!button("Play shown move")) {
              assert.ok(menuTrigger().hasAttribute("aria-describedby"));
              assert.match(document.querySelector("main").textContent, /outcome is unknown/);
              await clickAction("Retry");
            }
            await until(() => button("Play shown move"), "Again produces guided correction");
            assert.match(document.querySelector("main").textContent, /Marked for review/);
            assertQuietScreen();
            assertNoActiveCount();
            if (desktop) await clickAction("Play shown move");
            else await act(async () => {
              const space = new window.Event("keydown", { cancelable: true });
              Object.defineProperty(space, "code", { value: "Space" });
              window.dispatchEvent(space);
            });
          } else {
            if (nudge) {
              await move("d2d4");
              const reminder = () => document.querySelector("main").textContent.includes(
                `Try the move for ${label ?? "this repertoire"}.`);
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
            assert.doesNotMatch(document.querySelector("main").textContent, /Try the move for/);
            await clickAction("Retry");
          }
          await until(() => current?.opening.role === "recall" && button("Reveal answer"), "d4 remains a blind recall");
          assert.doesNotMatch(document.querySelector("main").textContent, /Play b4/);
          assertNoActiveCount();
          await move("d2d4");
          await until(() => current?.opening.role === "teach" && !button("Reveal answer"), "b4 is taught in the same run");
          assert.equal(button("Reveal answer"), undefined);
          assertQuietScreen();
          assert.equal(notesReads, 0, "saved notes stay unloaded until requested in the menu");
          await openMenu();
          await until(() => document.querySelector("dialog[open]")?.textContent.includes("Saved opening note"),
            "the actions menu shows the saved note");
          assert.match(document.querySelector("dialog[open]").textContent, /Play b4/);
          assert.equal(notesReads, 1);
          await act(async () => document.querySelector('button[aria-label="Close actions"]').click());
          assertNoActiveCount();
          await move("b2b4");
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
          await until(() => trace.next.length === 1 && button("Retry next card"),
            "accepted Teach and Leave lead to the interrupted Next");
          assert.match(document.querySelector("main").textContent, /selection timed out/i);
          assert.equal(trace.commands.length, steps.length);
          assert.equal(completionTimers, 0, "opening Leave has no separate completion-display timer");
          assert.doesNotMatch(document.querySelector("main").textContent, /Opening review complete|Practiced b4/);
          assert.equal(globalThis.openingJournal.pending, null);
          assert.deepEqual(trace.effects, [[21, miss ? "Again" : "Good"], [22, "Good"]]);
          assert.deepEqual(trace.resolved, trace.commands);
          assert.deepEqual(trace.saved.map(entry => entry.intent), trace.commands);
          const deliveries = trace.commands.flatMap((intent, index) =>
            (index === 0 && (miss || nudge)) || malformedAdvanceReceipt?.revision === intent.revision
              ? [intent, intent] : [intent]);
          assert.deepEqual(trace.posted, deliveries);
          const beforeNextRetry = trace.posted.length;
          await clickAction("Retry next card");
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
          else baseline = trace;
        } finally {
          playReply?.resolve();
          leaveReply?.resolve();
          nextReply?.resolve();
          await act(async () => root.unmount());
          http.mock.restore();
        }
      }
    }
    for (const scenario of ["straight", "lost Next", "reload", "overlay", "hidden", "branch"]) {
      const module = { exports: {} };
      new Function("require", "module", "exports", bundle.text)(createRequire(import.meta.url), module, module.exports);
      const { Study, Notifications } = module.exports;
      const board = new Chess();
      for (const san of ["e4", "e5", "Nf3", "Nc6"]) board.move(san);
      const position = (opening, interactive = true) => ({
        dataset, attempt: opening.run, kind: "opening", activity_mode: "opening_line",
        color: "white", study_day: day, fen: board.fen(), result: null,
        legal: interactive ? board.moves({ verbose: true }).map(move => move.lan) : [],
        opening: { assessment: null, feedback: null, role: null, ...opening },
      });
      const initial = position({ run, revision: 4, index: 2, prompts: 3, phase: "prompt", role: "scheduled" });
      board.move("Bc4");
      const complete = position({ run, revision: 5, index: 2, prompts: 3, phase: "complete",
        settled_feedback: true, assessment: 21,
        feedback: { before: initial.fen, moves: ["f1c4"], correct: true, rating: "Good", shown: null },
      }, false);
      board.move("Bc5");
      const successor = position({ run: run + 1, revision: 0, index: 3, prompts: 4, phase: "prompt",
        role: "scheduled", arrival: { fen: complete.fen, moves: ["f8c5"] },
      });
      board.reset();
      const reset = position({ run: run + 1, revision: 0, index: 0, prompts: 4, phase: "prompt",
        role: "recall" });
      const nextBodies = [];
      const posted = [];
      const cues = [];
      const frames = [];
      const leaveResponse = Promise.withResolvers();
      const nextResponse = Promise.withResolvers();
      let current = initial;
      globalThis.openingJournal = {
        pending: null, leave: null,
        async save(entry) { this.pending = entry; return { saved: entry, status: "pending" }; },
        async resolve() { this.pending = null; },
        async handoff(intent) { this.pending = null; this.leave = intent; return true; },
      };
      const http = t.mock.method(globalThis, "fetch", async (path, options) => {
        switch (new URL(path, "http://tempo.test").pathname) {
          case "/api/context": return Response.json({ dataset });
          case "/api/study": return Response.json(current);
          case "/api/study/focus": return Response.json(null);
          case "/api/study/counts":
            return Response.json({ dataset, day, reviews: 2, new: 0, captured: 0, games: 0, immediate: 0, preparing: false });
          case "/api/study/opening-label":
          case "/api/study/game-departure": return Response.json(null);
          case "/api/study/opening-corrections": return Response.json({ state: "unavailable" });
          case "/api/study/opening-handoff": return Response.json(Boolean(current));
          case "/api/study/opening-line": {
            const intent = JSON.parse(options.body);
            posted.push(intent.action);
            if (intent.action.kind === "leave") {
              current = null;
              await leaveResponse.promise;
            } else {
              assert.equal(intent.action.movement, "f1c4");
              current = complete;
            }
            return Response.json({ ...intent, view: current });
          }
          case "/api/study/next": {
            nextBodies.push(JSON.parse(options.body));
            if (["lost Next", "reload"].includes(scenario)) {
              const { arrival, ...opening } = successor.opening;
              current = { ...successor, opening };
              if (nextBodies.length === 1) return new Promise(() => {});
            } else {
              await nextResponse.promise;
              current = ["branch", "overlay", "hidden"].includes(scenario) ? reset : successor;
            }
            return Response.json(current);
          }
          default: assert.fail("Unexpected Study request " + path);
        }
      });
      let root = createRoot(document.querySelector("main"));
      const sounds = { play: cue => cues.push(cue), cancel() {} };
      const render = overlayOpen => act(async () => root.render(createElement(Notifications, null,
        createElement(Study, { sounds, playbackDelayMs: 30, overlayOpen }))));
      const display = () => document.querySelector(".board-display");
      const interactive = () => document.querySelector('[aria-label="Interactive chessboard"]')
        ?.getAttribute("aria-disabled") === "false";
      const record = () => {
        if (display()?.dataset.fen) frames.push({ fen: display().dataset.fen, interactive: interactive() });
      };
      const observer = new window.MutationObserver(record);
      observer.observe(document.querySelector("main"), {
        subtree: true, childList: true, attributes: true, attributeFilter: ["data-fen", "aria-disabled"],
      });
      try {
        await render(false);
        await until(interactive, "Bc4 is available");
        await move("f1c4");
        await until(() => posted.at(-1)?.kind === "leave", "settled Bc4 Leave is delivered");
        assert.equal(display().dataset.fen, complete.fen);
        frames.length = 0;
        cues.length = 0;
        record();
        if (scenario === "overlay") await render(true);
        if (scenario === "hidden") {
          await act(async () => {
            Object.defineProperty(document, "hidden", { configurable: true, value: true });
            document.dispatchEvent(new window.Event("visibilitychange"));
          });
        }
        await act(async () => leaveResponse.resolve());
        if (["overlay", "hidden"].includes(scenario)) {
          await until(() => globalThis.openingJournal.leave, "Leave is accepted while motion is held");
          assert.deepEqual(nextBodies, []);
          assert.equal(interactive(), false);
          if (scenario === "overlay") await render(false);
          else await act(async () => {
            delete document.hidden;
            document.dispatchEvent(new window.Event("visibilitychange"));
          });
        }
        await until(() => nextBodies.length > 0, "first Next delivery");
        assert.deepEqual(nextBodies[0], ["overlay", "hidden"].includes(scenario)
          ? { dataset, after: null }
          : { dataset, after: null, opening_from: { run, revision: 5 } });
        if (scenario === "lost Next") {
          await until(() => button("Retry next card"), "the committed Next reply times out");
          await clickAction("Retry next card");
          await until(interactive, "retry resumes the committed c3 prompt");
          assert.deepEqual(nextBodies[1], { dataset, after: null });
          assert.equal(display().dataset.fen, successor.fen);
          assert.deepEqual(cues, []);
        } else if (scenario === "reload") {
          await act(async () => root.unmount());
          root = createRoot(document.querySelector("main"));
          await render(false);
          await until(interactive, "Current resumes the committed c3 prompt after remount");
          assert.equal(display().dataset.fen, successor.fen);
          assert.equal(nextBodies.length, 1);
          assert.deepEqual(cues, []);
        } else {
          await act(async () => nextResponse.resolve());
          await until(interactive, "successor board is interactive");
          if (scenario === "straight") {
            assert.equal(display().dataset.fen, successor.fen);
            assert.ok(frames.some(frame => frame.fen === successor.fen && !frame.interactive),
              "the Bc5 frame is locked through animation");
            assert.ok(frames.every(frame => [complete.fen, successor.fen].includes(frame.fen)),
              JSON.stringify(frames));
            assert.deepEqual(cues, ["move-opponent"]);
          } else {
            assert.equal(display().dataset.fen, reset.fen);
            assert.deepEqual(cues, []);
          }
        }
        assert.deepEqual(posted.map(action => action.kind), ["play", "leave"],
          "c3 stays unanswered and the handoff never replays a command");
      } finally {
        observer.disconnect();
        if (scenario === "hidden") delete document.hidden;
        leaveResponse.resolve();
        nextResponse.resolve();
        await act(async () => root.unmount());
        http.mock.restore();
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
      const unavailable = () => main.textContent.includes("Study can’t load another card right now.");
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
      await until(unavailable, "three failed retries keep the accepted result and offer manual recovery", 350);
      assert.equal(deliveries, 4, "the terminal result does not restart selection");
      assert.match(main.textContent, /Good/);
      assert.doesNotMatch(main.textContent, /No study cards/);
      await act(async () => click("Retry next card"));
      await until(() => button("Reveal answer"), "manual recovery sends only the same Next");
      assert.equal(deliveries, 5);

      deliveries = 0;
      deferFirstNext = Promise.withResolvers();
      await act(async () => render("expiry"));
      await until(() => deliveries === 1, "first automatic Next is in flight");
      await act(async () => render("expiry", true));
      let now = performance.now();
      const clock = t.mock.method(performance, "now", () => now);
      try {
        await act(async () => deferFirstNext.resolve());
        now += 3_500;
        await act(async () => render("expiry"));
        await until(unavailable, "the covered retry expires without another request");
        assert.equal(deliveries, 1, "uncovering cannot start a new automatic retry window");
        assert.ok(button("Retry next card"));
      } finally {
        clock.mock.restore();
      }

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

      for (const change of ["end", "peer"]) {
        replacement = false;
        holdFocusRetry = true;
        deliveries = 0;
        preparingDeliveries = 1;
        observedNextScopes = [];
        const originalFocus = { dataset, request: "original-focus", day,
          scope: { repertoire: "italian", color: "white", line: "selected" }, remaining_slots: 1, paused: false };
        focus = originalFocus;
        const now = performance.now();
        const clock = t.mock.method(performance, "now", () => now);
        try {
          await act(async () => render(change));
          await until(() => button("End focused study") && button("Next card"), "mounted Study restores persisted Focus");
          await act(async () => click("Next card"));
          await until(() => main.textContent.includes("Preparing the next card"), "the focused Next retry is pending");
          assert.deepEqual(observedNextScopes, [originalFocus.request]);
          if (change === "end") {
            await act(async () => click("End focused study"));
            await until(() => focusStops === 1 && !button("End focused study"), "the Focus stop has settled");
          } else {
            focus = { ...originalFocus, request: "peer-focus", scope: { ...originalFocus.scope, line: null } };
            await act(async () => window.dispatchEvent(new window.Event("focus")));
            await until(() => main.textContent.includes("Learning new moves from a repertoire"), "Study observes the peer's Focus");
          }
          await act(() => new Promise(resolve => armTimer(resolve, 350)));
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
      contents: 'export { OpeningLineBoard, decodeOpeningLine } from "./src/opening_line.jsx";',
      resolveDir: uiDir,
    },
    bundle: true, platform: "node", format: "cjs", external: ["react", "react-dom"],
    loader: { ".svg": "dataurl" }, write: false,
  });
  const { document, window } = parseHTML("<html><body><main></main></body></html>");
  window.matchMedia = () => ({ matches: true });
  window.HTMLElement.prototype.getBoundingClientRect = () => ({ left: 0, top: 0, width: 500, height: 500 });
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
      assessment: null, repertoire_label: "Italian repertoire",
      feedback: { before, moves: ["e2e4"], shown: null, correct: true, rating: null },
    },
  };
  const requests = [];
  const commands = [];
  const glyphs = () => Response.json({ move: ["only_move"], played: ["white_better"] });
  const deferred = Promise.withResolvers();
  let deferFeedback = false;
  const signals = [];
  t.mock.method(globalThis, "fetch", async (path, { signal }) => {
    const url = new URL(path, "http://tempo.test");
    requests.push(url.pathname + url.search);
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
    const { OpeningLineBoard, decodeOpeningLine } = module.exports;
    for (const settled of [false, true]) {
      const root = createRoot(document.querySelector("main"));
      const view = structuredClone(retained);
      if (settled) view.opening.settled_feedback = true;
      const card = decodeOpeningLine(view, dataset);
      try {
        await act(async () => root.render(createElement(OpeningLineBoard, {
          card, send: command => commands.push(command), playbackDelayMs: 0,
          sounds: { cancel() {}, play() {}, activation() {} },
        })));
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

    const root = createRoot(document.querySelector("main"));
    const view = structuredClone(retained);
    view.fen = before;
    view.legal = new Chess(before).moves({ verbose: true }).map(move => move.lan);
    Object.assign(view.opening, {
      phase: "correction", guide: "e2e4", settled_feedback: true, assessment: 21,
      feedback: { before, moves: [], correct: false, rating: "Again", shown: "e2e4" },
    });
    const card = decodeOpeningLine(view, dataset);
    const sounds = { cancel() {}, play() {}, activation() {} };
    const render = blocked => act(async () => root.render(createElement(OpeningLineBoard, {
      card, blocked, send: () => {}, playbackDelayMs: 0, sounds, actionsOpen: true,
    })));
    try {
      await render(false);
      await act(() => new Promise(resolve => requestAnimationFrame(resolve)));
      assert.equal(document.querySelectorAll(".cg-shapes line").length, 2,
        "both the repertoire move and the game departure appear on the board");
      await render(true);
      deferFeedback = true;
      await render(false);
      assert.equal(signals.length, 2, "the current result starts one of each optional read");
      assert.equal([...document.querySelectorAll("button")].find(button => button.textContent === "Play shown move")?.disabled,
        false, "optional reads do not gate a correction");
      await render(true);
      assert.ok(signals.every(signal => signal.aborted), "an invalidated Study card cancels both reads");
      await act(async () => deferred.resolve());
      await act(() => new Promise(resolve => requestAnimationFrame(resolve)));
      assert.equal(document.querySelector('[alt="Only move"]'), null);
      assert.equal(document.querySelector('p.feedback'), null);
      assert.equal(document.querySelectorAll(".cg-shapes line").length, 1, "the stale departure arrow is cleared");
      assert.equal(signals.length, 2, "the invalidated card does not start replacement reads");
    } finally {
      deferred.resolve();
      await act(async () => root.unmount());
    }
  } finally {
    Object.assign(globalThis, previous);
  }
});
