import assert from "node:assert/strict";
import { createRequire } from "node:module";
import { fileURLToPath } from "node:url";
import { test } from "node:test";
import { setTimeout as waitForTimer } from "node:timers/promises";
import { Chess } from "chess.js";
import { build } from "esbuild";
import { parseHTML } from "linkedom";
import { act, createElement } from "react";
import { createRoot } from "react-dom/client";

test("Study shows provisional counts without granting them queue or command authority", t => exerciseStudy(t));

for (const path of ["study", "context", "summaries", "study/next", "study/add-new"]) {
  test("mounted Study admits only one physical delivery for " + path, t => exerciseStudy(t, path));
}

async function exerciseStudy(t, heldPath) {
  const uiDir = fileURLToPath(new URL(".", import.meta.url));
  const { outputFiles: [bundle] } = await build({
    stdin: {
      contents: 'export { Study } from "./src/study.jsx"; export { Notifications } from "./src/notifications.jsx";',
      resolveDir: uiDir,
    },
    bundle: true, platform: "node", format: "cjs", external: ["react", "react-dom"],
    loader: { ".svg": "dataurl" }, write: false,
    plugins: [{
      name: "empty Study journals",
      setup(plugin) {
        plugin.onResolve({ filter: /^\.\/(answer-journal|puzzle-journal)\.js$/ },
          args => ({ path: args.path, namespace: "fixture" }));
        plugin.onLoad({ filter: /journal\.js$/, namespace: "fixture" }, args => ({
          resolveDir: uiDir,
          contents: args.path.includes("answer")
            ? `export * from "./src/answer-journal.js";
               export const pendingCardAction = async () => null;
               export const nextSavedAnswer = async () => null;
               export const nextOpeningAction = async () => null;
               export const savedOpeningLeave = async () => null;
               export const importPredecessorAnswer = async () => {};
               export const saveAnswer = async intent => intent;
               export const resolveAnswer = async () => {};`
            : `export * from "./src/puzzle-journal.js";
               export const nextPuzzleCommand = async () => null;
               export const importPuzzleCommand = async () => {};`,
        }));
      },
    }],
  });
  const { document, window } = parseHTML("<html><body><main></main></body></html>");
  const desktopMedia = Object.assign(new window.EventTarget(), { matches: true });
  window.matchMedia = () => desktopMedia;
  const journal = new Map();
  const globals = {
    window, document, HTMLElement: window.HTMLElement, IS_REACT_ACT_ENVIRONMENT: true,
    requestAnimationFrame: callback => setTimeout(callback, 0), cancelAnimationFrame: clearTimeout,
    getComputedStyle: () => ({ getPropertyValue: () => "" }),
    ResizeObserver: class { observe() {} disconnect() {} },
    sessionStorage: {
      getItem: key => journal.get(key) ?? null,
      setItem: (key, value) => journal.set(key, value),
      removeItem: key => journal.delete(key),
    },
  };
  const previous = Object.fromEntries(Object.keys(globals).map(key => [key, globalThis[key]]));
  Object.assign(globalThis, globals);
  const main = document.querySelector("main");
  const root = createRoot(main);
  let pendingCounts, pendingCorrections;
  try {
    const module = { exports: {} };
    new Function("require", "module", "exports", bundle.text)(createRequire(import.meta.url), module, module.exports);
    const { Study, Notifications } = module.exports;
    const chess = new Chess();
    const dataset = "retained";
    const day = "2026-12-08";
    const prompt = {
      dataset, attempt: 19, kind: "tactic", activity_mode: "single_answer", color: "white",
      fen: chess.fen(), legal: chess.moves({ verbose: true }).map(move => move.lan), result: null,
    };
    let current = ["context", "study/next"].includes(heldPath) ? null : prompt;
    const held = Promise.withResolvers();
    const delivery = "/api/" + heldPath;
    const addition = { dataset, day, request: "1".repeat(32), kind: "opening", quantity: 5 };
    if (heldPath === "study/add-new") journal.set("tempo.study.add-new:" + dataset, JSON.stringify(addition));
    let totals = null;
    let countsUnavailable = false;
    let currentUnavailable = false;
    let nextUnavailable = false;
    const commands = [];
    const reads = [];
    const unexpected = [];
    let answer = Promise.withResolvers();
    let correctionCount = { dataset, day, state: "exact", count: 0 };
    let correctionUnavailable = false;
    let additionAttempts = 0;
    t.mock.method(globalThis, "fetch", async (path, options) => {
      const endpoint = new URL(path, "http://tempo.test").pathname;
      if (options?.method === "POST") commands.push({ path: endpoint, body: JSON.parse(options.body) });
      else reads.push(endpoint);
      if (heldPath && endpoint === delivery) {
        // Ignore AbortSignal, including after headers on the Context route.
        if (heldPath === "context") return { ok: true, json: async () => {
          await held.promise;
          return { dataset };
        }};
        await held.promise;
      }
      switch (endpoint) {
        case "/api/study": return currentUnavailable
          ? Response.json({ code: "view_unavailable" }, { status: 503 }) : Response.json(current);
        case "/api/context": return Response.json({ dataset });
        case "/api/study/next": return nextUnavailable
          ? Response.json({ code: "study_unavailable" }, { status: 503 }) : Response.json(null);
        case "/api/study/counts": {
          const fetched = totals;
          if (pendingCounts) await pendingCounts.promise;
          return countsUnavailable
            ? Response.json({ code: "view_unavailable" }, { status: 503 }) : Response.json(fetched);
        }
        case "/api/study/opening-corrections": {
          const fetched = correctionCount;
          if (pendingCorrections) await pendingCorrections.promise;
          return correctionUnavailable
            ? Response.json({ code: "view_unavailable" }, { status: 503 }) : Response.json(fetched);
        }
        case "/api/study/opening-focus": return Response.json({ focus: null });
        case "/api/study/card-notes": return Response.json(null);
        case "/api/study/tactic-feedback/19":
        case "/api/move-glyphs/study/19":
        case "/api/study/notes/19/address": return Response.json(null);
        case "/api/study/answer": return answer.promise;
        case "/api/study/add-new": return ++additionAttempts === 1
          ? Response.json({ code: "study_preparation_unavailable" }, { status: 503 })
          : Response.json({ status: "added", added: 5 });
        default:
          unexpected.push(endpoint);
          assert.fail("Unexpected Study request " + path);
      }
    });
    const sounds = { play() {}, cancel() {} };
    const mount = () => act(async () => root.render(createElement(Notifications, null,
      createElement(Study, { sounds }))));
    const refresh = () => act(async () => window.dispatchEvent(new window.Event("focus")));
    const summary = () => main.querySelector(".study-queue-summary").textContent;
    const button = name => [...main.querySelectorAll("button")].find(element => element.textContent === name);

    if (heldPath) {
      t.mock.timers.enable({ apis: ["setTimeout"] });
      const tick = delay => act(async () => { t.mock.timers.tick(delay); });
      const visibility = hidden => act(async () => {
        document.hidden = hidden;
        document.dispatchEvent(new window.Event("visibilitychange"));
      });
      const count = endpoint => reads.filter(name => name === endpoint).length;
      await mount();
      try {
        if (heldPath === "study/next" || heldPath === "study/add-new") {
          const next = heldPath === "study/next";
          const sent = () => commands.filter(command => command.path === delivery).map(command => command.body);
          const expected = next ? { after: null, dataset } : addition;
          assert.deepEqual(sent(), [expected]);
          await tick(next ? 3001 : 5001);
          await tick(next ? 101 : 301);
          assert.deepEqual(sent(), [expected], "timed-out delivery is physically unresolved");
          if (!next) assert.deepEqual(JSON.parse(journal.get("tempo.study.add-new:" + dataset)), addition);
          await act(async () => held.resolve());
          await tick(next ? 251 : 751);
          assert.deepEqual(sent(), [expected, expected], "retry original identity only once the transport settles");
        } else {
          if (heldPath === "summaries") {
            reads.length = 0;
            pendingCounts = Promise.withResolvers();
            pendingCorrections = Promise.withResolvers();
            await refresh();
          }
          for (const hide of [true, false, true, false]) await visibility(hide);
          if (heldPath === "summaries") {
            assert.deepEqual([count("/api/study/counts"), count("/api/study/opening-corrections")], [1, 1]);
            assert.equal(button("Reveal answer").disabled, false);
            await act(async () => {
              pendingCounts.resolve();
              pendingCorrections.resolve();
              pendingCounts = pendingCorrections = null;
            });
            assert.deepEqual([count("/api/study/counts"), count("/api/study/opening-corrections")], [2, 2]);
          } else {
            assert.equal(count(delivery), 1, "cancelled delivery still owns the slot");
            assert.deepEqual(commands, []);
            await act(async () => held.resolve());
            assert.equal(count(delivery), 2);
            if (heldPath === "study") assert.equal(button("Reveal answer").disabled, false);
            else assert.deepEqual(commands.map(command => command.path), ["/api/study/next"]);
          }
        }
      } finally {
        held.resolve();
      }
      return;
    }
    await mount();
    assert.doesNotMatch(summary(), /Updating counts…/);
    assert.doesNotMatch(summary(), /\d+ new|\d+ reviews/);
    assert.equal(button("Add more today").disabled, true, "unknown counts do not invent a Study day");
    assert.equal(button("Reveal answer").disabled, false);

    // The split is synthetic; the reported live response only established the combined 656.
    totals = { dataset, day, new: 20, reviews: 374, captured: 6, games: 650, immediate: 656, preparing: true, opening_order: "maia" };
    await refresh();
    assert.match(summary(), /20 new · 374 reviews · 6 captured puzzles · 650 game puzzles/);
    assert.doesNotMatch(summary(), /Updating/);
    assert.equal(button("Reveal answer").disabled, false);
    await act(async () => button("Add more today").click());
    assert.equal(button("Add cards").disabled, false,
      "a fresh preparing response retains Add more's existing admission behavior");
    assert.deepEqual(commands, [], "displaying provisional counts does not select or grade work");

    totals = { ...totals, new: { at_least: 0 }, games: { at_least: 0 }, immediate: { at_least: 6 } };
    await refresh();
    assert.match(summary(), /20 new · 374 reviews · 6 captured puzzles · 650 game puzzles.*Updating counts…/);
    assert.equal(button("Reveal answer").disabled, false, "provisional counts do not gate the issued card");

    totals = { ...totals, new: 19, reviews: 373, captured: 5, games: 650, immediate: 655, preparing: false };
    await refresh();
    assert.match(summary(), /19 new · 373 reviews · 5 captured puzzles · 650 game puzzles/);
    assert.doesNotMatch(summary(), /[Uu]pdating|Last reported/);

    assert.match(summary(), /0 opening corrections from games/);
    const activeBoard = main.querySelector(".study-board");
    correctionCount = { dataset, day, state: "exact", count: 1 };
    await refresh();
    assert.match(summary(), /1 opening correction from games/);
    correctionCount = { dataset, day, state: "updating" };
    await refresh();
    assert.match(summary(), /1 opening correction from games.*Updating counts…/);
    assert.equal(main.querySelector(".study-board"), activeBoard);
    assert.equal(button("Reveal answer").disabled, false);
    correctionCount = { dataset, day, state: "exact", count: 0 };
    await refresh();
    const confirmed = summary();
    const countReads = () => reads.filter(endpoint => endpoint === "/api/study/counts").length;
    const beforeRefresh = countReads();
    const releaseCounts = () => act(async () => {
      const finished = pendingCounts;
      pendingCounts = null;
      finished.resolve();
    });
    pendingCounts = Promise.withResolvers();
    await refresh();
    await refresh();
    assert.equal(summary(), confirmed, "a pending passive refresh keeps confirmed counts steady");
    assert.equal(button("Add cards").disabled, false);
    assert.equal(countReads(), beforeRefresh + 1, "focus events coalesce during the same refresh");
    await releaseCounts();
    assert.equal(summary(), confirmed, "an unchanged successful refresh keeps the confirmed display");
    assert.equal(countReads(), beforeRefresh + 1);

    await act(async () => {
      document.hidden = true;
      document.dispatchEvent(new window.Event("visibilitychange"));
    });
    assert.match(summary(), /Updating counts…/);
    assert.equal(button("Add cards").disabled, true, "leaving Study invalidates add admission");
    pendingCounts = Promise.withResolvers();
    await act(async () => {
      document.hidden = false;
      document.dispatchEvent(new window.Event("visibilitychange"));
    });
    assert.equal(button("Add cards").disabled, true, "a pending read cannot renew an invalidated snapshot");
    await releaseCounts();
    assert.equal(summary(), confirmed);
    assert.equal(button("Add cards").disabled, false);
    assert.deepEqual(commands, []);

    pendingCorrections = Promise.withResolvers();
    correctionUnavailable = true;
    await refresh();
    assert.equal(button("Reveal answer").disabled, false);
    const delayedCorrections = pendingCorrections;
    pendingCorrections = null;
    await act(async () => delayedCorrections.resolve());
    await act(async () => new Promise(resolve => setTimeout(resolve, 350)));
    assert.match(summary(), /Opening corrections from games unavailable/);
    assert.doesNotMatch(summary(), /0 opening corrections/);
    assert.equal(main.querySelector(".study-board"), activeBoard);
    correctionUnavailable = false;
    await refresh();
    assert.match(summary(), /0 opening corrections from games/);

    countsUnavailable = true;
    await refresh();
    assert.match(summary(), /19 new · 373 reviews · 5 captured puzzles · 650 game puzzles/);
    assert.match(summary(), /Updating counts…/);
    assert.equal(button("Add cards").disabled, true, "stale display counts cannot authorize an addition");
    assert.equal(button("Reveal answer").disabled, false);
    await act(async () => new Promise(resolve => setTimeout(resolve, 350)));

    countsUnavailable = false;
    const completeTotals = totals;
    totals = { ...totals, games: undefined };
    await refresh();
    assert.match(summary(), /5 captured puzzles · 650 game puzzles/);
    assert.match(summary(), /Showing last reported counts/);
    assert.equal(button("Add cards").disabled, true, "an incomplete split cannot authorize an addition");

    totals = null;
    await refresh();
    assert.doesNotMatch(summary(), /Updating counts…/, "a settled empty response has no refresh in progress");
    assert.doesNotMatch(summary(), /19 new|373 reviews/, "a day with no published row clears the earlier snapshot");
    assert.equal(button("Add more today").disabled, true);
    totals = { ...completeTotals, day: "2026-12-09", new: { at_least: 0 }, preparing: true };
    await refresh();
    assert.match(summary(), /— new/);
    assert.doesNotMatch(summary(), /19 new/);
    totals = completeTotals;
    await refresh();

    totals = { ...completeTotals, dataset: "replacement", new: 999 };
    await refresh();
    assert.match(summary(), /Updating counts…/);
    assert.doesNotMatch(summary(), /999|19 new|373 reviews/);
    assert.equal(button("Add more today").disabled, true);
    assert.equal(button("Add cards").disabled, true);
    assert.deepEqual(commands, [], "a foreign summary cannot issue Study commands");

    await act(async () => root.render(null));
    current = null;
    nextUnavailable = true;
    totals = { dataset, day, new: 0, reviews: 0, captured: 0, games: 0, immediate: 0, preparing: true, order_has_work: null };
    await mount();
    assert.match(summary(), /0 new · 0 reviews · 0 captured puzzles · 0 game puzzles/);
    assert.match(main.textContent, /Reconnecting to Study/);
    for (const delay of [180, 330]) await act(async () => waitForTimer(delay));
    assert.match(main.textContent, /Study can’t load another card right now/);
    assert.doesNotMatch(main.textContent, /No study cards are ready now|Preparing today’s study cards/);
    assert.deepEqual(commands, Array(3).fill({ path: "/api/study/next", body: { after: null, dataset } }));
    await refresh();
    assert.equal(commands.length, 3, "provisional zero counts cannot drive another selection");

    totals = { ...totals, day: "2026-12-09", new: { at_least: 0 }, reviews: { at_least: 0 },
      captured: { at_least: 0 }, games: { at_least: 0 }, immediate: { at_least: 0 } };
    await refresh();
    assert.match(summary(), /— new · — reviews · — captured puzzles · — game puzzles.*Updating counts…/);
    assert.match(main.textContent, /Study can’t load another card right now/);
    assert.doesNotMatch(main.textContent, /No study cards are ready now|Preparing today’s study cards/);
    assert.equal(commands.length, 3, "incomplete lower bounds cannot drive another selection");

    await act(async () => root.render(null));
    commands.length = 0;
    nextUnavailable = false;
    totals = { dataset, day, new: 0, reviews: 0, captured: 0, games: 0, immediate: 0, preparing: false, order_has_work: false };
    await mount();
    assert.match(main.textContent, /No study cards are ready now/);
    totals = { ...totals, preparing: true, order_has_work: true };
    await refresh();
    assert.match(main.textContent, /Check whether study cards are ready/);
    assert.match(summary(), /0 new · 0 reviews/);
    assert.equal(commands.length, 1, "a published Game-only offer invalidates the empty message without making a command");

    await t.test("phone Study moves controls without changing accepted commands or recovery", async () => {
      await act(async () => root.render(null));
      commands.length = 0;
      current = prompt;
      totals = completeTotals;
      function setDesktop(matches) {
        desktopMedia.matches = matches;
        desktopMedia.dispatchEvent(new window.Event("change"));
      }
      setDesktop(false);
      t.mock.method(window.HTMLElement.prototype, "focus", function () {
        Object.defineProperty(document, "activeElement", { configurable: true, value: this });
      });
      await mount();

      function mountNativeDialog() {
        const dialog = main.querySelector(".floating-action-dialog");
        dialog.showModal = () => { dialog.open = true; };
        dialog.close = () => { dialog.open = false; };
        return dialog;
      }
      const dialog = mountNativeDialog();
      const trigger = main.querySelector(".floating-action-trigger");
      const click = element => act(async () => element.click());
      const opened = () => trigger.getAttribute("aria-expanded") === "true";
      const inline = name => main.querySelector(".study-detail").contains(button(name));

      assert.match(main.querySelector(".study-detail").textContent, /White to move/);
      assert.ok(dialog.contains(button("Reveal answer")));
      assert.equal(inline("Add more today"), false);
      const readCount = reads.length;
      await click(trigger);
      assert.equal(opened(), true);
      assert.equal(document.activeElement.getAttribute("aria-label"), "Close actions");
      await act(async () => dialog.dispatchEvent(new window.Event("cancel", { cancelable: true })));
      assert.equal(opened(), false);
      assert.equal(document.activeElement, trigger);
      await click(trigger);
      await click(dialog);
      assert.equal(opened(), false);
      assert.deepEqual(commands, []);
      assert.equal(reads.length, readCount);

      await click(trigger);
      await click(button("Add more today"));
      assert.equal(opened(), false);
      assert.equal(document.activeElement.localName, "select");
      const form = main.querySelector("form[aria-label='Add cards for today']");
      await act(async () => form.dispatchEvent(new window.Event("submit", { bubbles: true, cancelable: true })));
      const addition = commands[0];
      assert.equal(addition.path, "/api/study/add-new");
      assert.equal(addition.body.quantity, 5);
      assert.match(main.querySelector(".study-detail").textContent, /Reconnecting to confirm your addition/);
      await click(trigger);
      assert.equal(button("Add more today").disabled, true);
      await act(async () => setDesktop(true));
      assert.equal(main.querySelector(".floating-action-dialog"), null);
      assert.ok(inline("Reveal answer"));
      assert.match(main.querySelector(".study-detail").textContent, /Reconnecting to confirm your addition/);
      await act(async () => setDesktop(false));
      mountNativeDialog();
      assert.match(main.querySelector(".study-detail").textContent, /Reconnecting to confirm your addition/);
      await act(async () => waitForTimer(350));
      assert.deepEqual(commands, [addition, addition]);
      assert.equal(journal.size, 0, "only the matching receipt clears the saved addition");

      const currentTrigger = main.querySelector(".floating-action-trigger");
      await click(currentTrigger);
      const reveal = button("Reveal answer");
      await click(reveal);
      assert.equal(currentTrigger.getAttribute("aria-expanded"), "false");
      assert.deepEqual(commands[2], {
        path: "/api/study/answer", body: { dataset, attempt: prompt.attempt, played: null },
      });
      await click(currentTrigger);
      assert.equal(reveal.disabled, true);
      await click(reveal);
      assert.equal(commands.length, 3);
      // The visible read began before the accepted answer. Its reply may
      // arrive first, but the answer must fence it and request a newer view.
      const beforeAcceptance = countReads();
      totals = { ...completeTotals, new: 999 };
      pendingCounts = Promise.withResolvers();
      pendingCorrections = Promise.withResolvers();
      correctionUnavailable = true;
      await refresh();
      totals = { ...completeTotals, new: { at_least: 0 }, reviews: 372, preparing: true };
      await act(async () => answer.resolve(Response.json({
        answers: ["e2e4"], display_move: "e2e4", rating: "Again", feedback_title: "Tactic",
      })));
      assert.match(summary(), /19 new · 373 reviews/);
      await releaseCounts();
      assert.equal(countReads(), beforeAcceptance + 2);
      assert.match(summary(), /19 new · 372 reviews/);
      assert.doesNotMatch(summary(), /999 new|0 new/);
      totals = { ...completeTotals, new: 0, reviews: 372 };
      await refresh();
      assert.match(summary(), /0 new · 372 reviews/);
      assert.equal(currentTrigger.getAttribute("aria-expanded"), "false");
      assert.equal(reveal.isConnected, false);
      assert.ok(inline("Next card"));
      assert.equal(commands.length, 3, "rendering the accepted answer adds no delivery");

      await act(async () => root.render(null));
      commands.length = 0;
      current = { ...prompt, result: {
        answers: ["e2e4"], display_move: "e2e4", rating: "Good", feedback_title: "Tactic",
      } };
      nextUnavailable = false;
      await mount();
      mountNativeDialog();
      await click(main.querySelector(".floating-action-trigger"));
      await act(async () => waitForTimer(1600));
      assert.deepEqual(commands, [], "a visible action menu holds automatic Next");
      await click(main.querySelector("button[aria-label='Close actions']"));
      await act(async () => waitForTimer(900));
      assert.deepEqual(commands, [], "the phone shows the settled answer through the old deadline");
      await act(async () => waitForTimer(700));
      assert.deepEqual(commands, [{
        path: "/api/study/next", body: { after: prompt.attempt, dataset },
      }], "dismissing the menu resumes the original continuation");
      assert.ok(pendingCorrections, "Answer and Next completed with the correction read still held");
      const held = pendingCorrections;
      pendingCorrections = null;
      await act(async () => held.resolve());
      await act(async () => new Promise(resolve => setTimeout(resolve, 350)));
      assert.match(summary(), /Opening corrections from games unavailable/);
      correctionUnavailable = false;
    });

    await t.test("a rejected dataset cannot keep or redisplay its last counts", async () => {
      await act(async () => root.render(null));
      desktopMedia.matches = true;
      current = prompt;
      totals = completeTotals;
      answer = Promise.withResolvers();
      await mount();
      assert.match(summary(), /19 new · 373 reviews/);
      pendingCounts = Promise.withResolvers();
      await refresh();
      currentUnavailable = true;
      await act(async () => button("Reveal answer").click());
      await act(async () => answer.resolve(Response.json({ code: "stale_dataset" }, { status: 409 })));
      assert.doesNotMatch(summary(), /Updating counts…|19 new|373 reviews/,
        "the rejected dataset disables count reads until context recovers");
      await releaseCounts();
      assert.doesNotMatch(summary(), /19 new|373 reviews/, "the former dataset's in-flight response stays hidden");
    });
    assert.deepEqual(unexpected, []);
  } finally {
    pendingCounts?.resolve();
    pendingCorrections?.resolve();
    await act(async () => root.unmount());
    for (const [key, value] of Object.entries(previous)) {
      if (value === undefined) delete globalThis[key];
      else globalThis[key] = value;
    }
  }
}
