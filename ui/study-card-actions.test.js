import assert from "node:assert/strict";
import { createRequire } from "node:module";
import { fileURLToPath } from "node:url";
import { test } from "node:test";
import { build } from "esbuild";
import { installBoardGeometry, playBoardMove, pressBoardKey } from "./board-fixture.js";

test("card delivery retains a known Bury receipt and clears an oversized draft", async t => {
  const { outputFiles: [bundle] } = await build({
    absWorkingDir: fileURLToPath(new URL(".", import.meta.url)),
    entryPoints: ["src/study_card_actions.js"],
    bundle: true,
    format: "cjs",
    platform: "node",
    write: false,
    plugins: [{
      name: "card-journal-fixture",
      setup(builder) {
        builder.onResolve({ filter: /answer-journal\.js$/ }, () => ({ path: "journal", namespace: "fixture" }));
        builder.onLoad({ filter: /^journal$/, namespace: "fixture" }, () => ({
          contents: `
            export const cardActionScope = () => "study";
            export const pendingCardAction = async () => null;
            export const saveCardAction = command => globalThis.testCardJournal.save(command);
            export const acknowledgeCardAction = command => globalThis.testCardJournal.clear(command);
          `,
        }));
      },
    }],
  });
  let pending;
  let fails = true;
  globalThis.testCardJournal = {
    async save(command) {
      assert.ok(!pending || pending.request === command.request);
      pending = command;
    },
    async clear(command) {
      if (fails) throw new Error("IndexedDB cleanup failed");
      if (pending?.request === command.request) pending = undefined;
    },
  };
  const requests = [];
  let responseOverride;
  t.mock.method(globalThis, "fetch", async (path, options) => {
    requests.push(JSON.parse(options.body));
    if (responseOverride) return responseOverride;
    if (path === "/api/tactics/replace") return Response.json({ error: "Payload too large" }, { status: 413 });
    assert.equal(path, "/api/study/card-action");
    return Response.json({ kind: "buried", until: "2026-12-04" });
  });
  const module = { exports: {} };
  try {
    new Function("require", "module", "exports", bundle.text)(createRequire(import.meta.url), module, module.exports);
    const { deliverCardAction } = module.exports;
    const command = { dataset: "fixture", request: "one", action: { kind: "bury", day: "2026-12-03" } };
    assert.deepEqual(await deliverCardAction(command), { kind: "buried", until: "2026-12-04" });
    assert.equal(pending, command);
    assert.equal((await deliverCardAction(command)).kind, "buried");
    assert.deepEqual(requests, [command]);
    fails = false;
    await deliverCardAction(command);
    await Promise.resolve();
    assert.equal(pending, undefined);
    assert.deepEqual(requests, [command]);
    const oversized = { dataset: "fixture", request: "oversized", action: {
      kind: "replace_tactic", target: { card: "puzzle", version: "saved" }, name: "Puzzle", pgn: "Large PGN",
    } };
    await assert.rejects(deliverCardAction(oversized), { status: 413 });
    assert.equal(pending, undefined, "the editor can journal a corrected command after an oversized draft is rejected");

    const target = { card: "puzzle", version: "saved" };
    const cases = [
      [{ kind: "bury", day: "2028-02-28" }, { kind: "buried", until: "2028-02-30" }, { kind: "buried", until: "2028-02-29" }],
      [{ kind: "mark" }, { kind: "done" }, { kind: "marked" }],
      [{ kind: "edit", activity: { kind: "opening" } }, { kind: "editor", card_kind: "tactic", target },
        { kind: "editor", card_kind: "opening", target }],
      [{ kind: "edit", activity: { kind: "tactic" } }, { kind: "editor", card_kind: "tactic" },
        { kind: "editor", card_kind: "tactic", target }],
      [{ kind: "review" }, { kind: "editor", target }, { kind: "review" }],
      [{ kind: "open_authoring" }, { kind: "editor", target }, { kind: "review" }],
      [{ kind: "done" }, { kind: "marked" }, { kind: "done" }],
      [{ kind: "annotate", revision: 3 }, { kind: "annotated", revision: -1 }, { kind: "annotated", revision: 4 }],
      [{ kind: "remove_tactic" }, { kind: "done" }, { kind: "removed" }],
      [{ kind: "replace_tactic", target }, { kind: "renamed", target: { ...target, version: "other" } }, { kind: "renamed", target }],
      [{ kind: "replace_tactic", target }, { kind: "replaced", target }, { kind: "replaced", target: { ...target, card: "new" } }],
    ];
    for (const [index, [action, wrong, correct]] of cases.entries()) {
      const command = { dataset: "fixture", request: `receipt-${index}`, action };
      responseOverride = Response.json(wrong);
      await assert.rejects(deliverCardAction(command), /Retry the saved request/);
      assert.equal(pending, command, "an unconfirmed receipt leaves the original command pending");
      responseOverride = Response.json(correct);
      assert.deepEqual(await deliverCardAction(command), correct);
      assert.equal(pending, undefined);
    }
    const contradictions = [
      ["Bury cannot confirm the submitted day itself", { kind: "bury", day: "2028-02-28" },
        { kind: "buried", until: "2028-02-28" }, { kind: "buried", until: "2028-02-29" }],
      ["annotation cannot confirm its unchanged base revision", { kind: "annotate", revision: 3 },
        { kind: "annotated", revision: 3 }, { kind: "annotated", revision: 4 }],
    ];
    for (const [name, action, wrong, correct] of contradictions) {
      await t.test(name, async () => {
        const command = { dataset: "fixture", request: `contradiction-${action.kind}`, action };
        const start = requests.length;
        responseOverride = Response.json(wrong);
        await assert.rejects(deliverCardAction(command), /Retry the saved request/);
        assert.equal(pending, command);
        responseOverride = Response.json(correct);
        assert.deepEqual(await deliverCardAction(command), correct);
        assert.deepEqual(requests.slice(start), [command, command]);
        assert.equal(pending, undefined);
      });
    }
    responseOverride = new Response("private malformed content");
    const malformed = { dataset: "fixture", request: "non-json-receipt", action: { kind: "mark" } };
    await assert.rejects(deliverCardAction(malformed), { message: "Tempo could not confirm the card change. Retry the saved request." });
    assert.equal(pending, malformed);
  } finally {
    delete globalThis.testCardJournal;
  }
});

test("opening edit receipts settle only their originating command variant", async t => {
  const { parseHTML } = await import("linkedom");
  const { act, createElement } = await import("react");
  const { createRoot } = await import("react-dom/client");
  const { document, window } = parseHTML("<html><body><main></main></body></html>");
  window.matchMedia = () => ({ matches: true });
  const { outputFiles: [bundle] } = await build({
    absWorkingDir: fileURLToPath(new URL(".", import.meta.url)),
    entryPoints: ["src/line_edit_journal.js"], bundle: true, platform: "node", format: "cjs",
    external: ["react", "react-dom"], loader: { ".svg": "dataurl" }, write: false,
  });
  const storage = new Map();
  const fakeGlobals = { window, document, Event: window.Event, IS_REACT_ACT_ENVIRONMENT: true,
    localStorage: { getItem: key => storage.get(key) ?? null, setItem: (key, value) => storage.set(key, value),
      removeItem: key => storage.delete(key) },
    navigator: { locks: { request: async (_, options, work) => (work ?? options)({}) } },
  };
  const previous = Object.fromEntries(Object.keys(fakeGlobals).map(key => [key, Object.getOwnPropertyDescriptor(globalThis, key)]));
  for (const [key, value] of Object.entries(fakeGlobals)) Object.defineProperty(globalThis, key, { value, configurable: true });
  const dataset = "opening-edit-dataset";
  const request = "4c5bbb37-7c5f-4904-9748-3d421f78fe79";
  const remove = { name: "Opening", command: { kind: "remove_reply", dataset, request, card: "a".repeat(64), preview: "b".repeat(64) } };
  const replace = { name: "Opening", command: { kind: "replace_reply", dataset, request,
    line_id: "line", revision: 4, ply: 0, movement: "e2e4" } };
  const directEdit = { name: "Opening", command: { kind: "edit_route", dataset,
    line_id: "line", revision: 4, moves: ["e2e4"] } };
  const repertoire = { id: "repertoire", color: "white" };
  const removed = { kind: "removed", revision: 5, repertoire };
  const replaced = { id: "new-line", revision: 5, requeued: 0, repertoire };
  const routeEdited = { kind: "route_edited", id: "new-line", revision: 6, requeued: 0, repertoire };
  const key = "tempo-line-edit:" + dataset;
  try {
    const module = { exports: {} };
    new Function("require", "module", "exports", bundle.text)(createRequire(import.meta.url), module, module.exports);
    const { deliverLineEdit, useLineEditStatus } = module.exports;
    await t.test("direct response cannot settle removal or replacement with the other shape", async sub => {
      const posted = [];
      const direct = [replaced, removed, removed, replaced, replaced, routeEdited];
      sub.mock.method(globalThis, "fetch", async (path, options) => {
        assert.equal(path, "/api/openings/edit");
        posted.push(JSON.parse(options.body));
        return Response.json(direct.shift());
      });
      try {
        for (const [entry, correct] of [[remove, removed], [replace, replaced], [directEdit, routeEdited]]) {
          await assert.rejects(deliverLineEdit(entry), /Save confirmation was incomplete/);
          assert.equal(storage.get(key), JSON.stringify(entry));
          assert.deepEqual(await deliverLineEdit(entry), correct);
          assert.equal(storage.has(key), false);
        }
        assert.deepEqual(posted, [remove.command, remove.command, replace.command, replace.command,
          directEdit.command, directEdit.command]);
      } finally {
        storage.clear();
      }
    });

    await t.test("a trim receipt must match the selected repertoire and archival outcome", async sub => {
      const archived = { kind: "route_trimmed", id: "line", revision: 5, archived: true, requeued: 0, repertoire };
      const kept = { ...archived, id: "short-line", archived: false };
      const cases = [
        { moves: [], wrong: kept, accepted: archived }, // Retained legacy empty prefix always archives.
        { moves: ["e2e4"], expectedArchived: false, wrong: archived, accepted: kept },
        { moves: ["e2e4"], expectedArchived: true, wrong: kept, accepted: archived },
      ];
      const posted = [];
      let replies;
      sub.mock.method(globalThis, "fetch", async (path, options) => {
        assert.equal(path, "/api/openings/edit");
        posted.push(options.body);
        return Response.json(replies.shift());
      });
      for (const { moves, expectedArchived, wrong, accepted } of cases) {
        const trim = { name: "Opening", expectedRepertoire: repertoire, expectedArchived, command: {
          kind: "trim_route", dataset, line_id: "line", revision: 4, moves,
        } };
        replies = [routeEdited, { ...accepted, repertoire: { ...repertoire, id: "wrong" } }, wrong, accepted];
        posted.length = 0;
        for (let attempt = 0; attempt < 3; attempt++) {
          await assert.rejects(deliverLineEdit(trim), /Save confirmation was incomplete/);
          assert.equal(storage.get(key), JSON.stringify(trim));
        }
        assert.deepEqual(await deliverLineEdit(trim), accepted);
        assert.deepEqual(posted, Array(4).fill(JSON.stringify(trim.command)));
        assert.equal(storage.has(key), false);
      }
    });

    await t.test("live trim retries share the dispatched request and retain uncertain bytes", async sub => {
      const trim = { name: "Opening", expectedRepertoire: repertoire, expectedArchived: false, command: {
        kind: "trim_route", dataset, line_id: "line", revision: 4, moves: ["e2e4"],
      } };
      const accepted = { kind: "route_trimmed", id: "short-line", revision: 5, archived: false, requeued: 0, repertoire };
      const held = [];
      let hold = true;
      sub.mock.method(navigator.locks, "request", async (_, options, work) => {
        const callback = work ?? options;
        if (hold) return new Promise((resolve, reject) => held.push(() => Promise.resolve().then(() => callback({})).then(resolve, reject)));
        return callback({});
      });
      const posted = [];
      let rejectPost;
      sub.mock.method(globalThis, "fetch", async (path, options) => {
        assert.equal(path, "/api/openings/edit");
        posted.push(options.body);
        if (posted.length === 1) return new Promise((_, reject) => { rejectPost = reject; });
        return Response.json(accepted);
      });
      const first = deliverLineEdit(trim, () => true);
      const second = deliverLineEdit(trim, () => true);
      assert.equal(held.length, 2, "each live caller owns admission until actual dispatch");
      assert.equal(posted.length, 0);
      hold = false;
      for (const release of held) await release();
      for (let turn = 0; turn < 10 && !rejectPost; turn++) await Promise.resolve();
      assert.equal(posted.length, 1);
      assert.equal(storage.get(key), JSON.stringify(trim));
      const both = Promise.allSettled([first, second]);
      rejectPost(new TypeError("lost accepted response"));
      const uncertain = await both;
      assert.ok(uncertain.every(result => result.status === "rejected"));
      assert.equal(storage.get(key), JSON.stringify(trim));
      assert.deepEqual(await deliverLineEdit(trim), accepted);
      assert.deepEqual(posted, Array(2).fill(JSON.stringify(trim.command)));
      assert.equal(storage.has(key), false);
    });

    await t.test("a queued trim retry cannot resurrect bytes after its peer accepted", async sub => {
      const trim = { name: "Opening", expectedRepertoire: repertoire, expectedArchived: false, command: {
        kind: "trim_route", dataset, line_id: "line", revision: 4, moves: ["e2e4"],
      } };
      const accepted = { kind: "route_trimmed", id: "short-line", revision: 5, archived: false, requeued: 0, repertoire };
      const held = [];
      let hold = true;
      sub.mock.method(navigator.locks, "request", async (_, options, work) => {
        const callback = work ?? options;
        if (hold) return new Promise((resolve, reject) => held.push(() => Promise.resolve().then(() => callback({})).then(resolve, reject)));
        return callback({});
      });
      const posted = [];
      let acceptPost;
      sub.mock.method(globalThis, "fetch", async (path, options) => {
        assert.equal(path, "/api/openings/edit");
        posted.push(options.body);
        return new Promise(resolve => { acceptPost = () => resolve(Response.json(accepted)); });
      });
      const first = deliverLineEdit(trim, () => true);
      const second = deliverLineEdit(trim, () => true);
      assert.equal(held.length, 2);
      hold = false;
      await held[0]();
      for (let turn = 0; turn < 10 && !acceptPost; turn++) await Promise.resolve();
      assert.equal(posted.length, 1);
      acceptPost();
      assert.deepEqual(await first, accepted);
      assert.equal(storage.has(key), false);
      await held[1]();
      assert.deepEqual(await second, accepted);
      assert.deepEqual(posted, [JSON.stringify(trim.command)]);
      assert.equal(storage.has(key), false);
    });

    await t.test("an uncertain opening edit retains its exact request and retries it", async sub => {
      const posted = [];
      const armTimer = globalThis.setTimeout;
      sub.mock.method(globalThis, "setTimeout", (callback, delay, ...args) =>
        armTimer(callback, delay === 5000 ? 10 : delay, ...args));
      sub.mock.method(globalThis, "fetch", async (path, options) => {
        assert.equal(path, "/api/openings/edit");
        posted.push(options.body);
        if (posted.length === 1) return new Promise(() => {});
        return Response.json(routeEdited);
      });
      try {
        await assert.rejects(deliverLineEdit(directEdit), { name: "TimeoutError" });
        assert.equal(storage.get(key), JSON.stringify(directEdit));
        assert.deepEqual(await deliverLineEdit(directEdit), routeEdited);
        assert.deepEqual(posted, [JSON.stringify(directEdit.command), JSON.stringify(directEdit.command)]);
        assert.equal(storage.has(key), false);
      } finally {
        storage.clear();
      }
    });

    await t.test("withheld direct edit clears its unaccepted journal command", async sub => {
      sub.mock.method(globalThis, "fetch", async (path, options) => {
        assert.equal(path, "/api/openings/edit");
        assert.deepEqual(JSON.parse(options.body), directEdit.command);
        return Response.json({ code: "opening_answer_withheld", error: "Finish the active Study exercise." },
          { status: 409 });
      });
      await assert.rejects(deliverLineEdit(directEdit), { code: "opening_answer_withheld" });
      assert.equal(storage.has(key), false);
    });

    await t.test("staged replacement requires a changed line and the next publication revision", async sub => {
      const direct = [{ ...replaced, revision: replace.command.revision }, { ...replaced, id: replace.command.line_id }, replaced];
      sub.mock.method(globalThis, "fetch", async (path, options) => {
        assert.equal(path, "/api/openings/edit");
        assert.deepEqual(JSON.parse(options.body), replace.command);
        return Response.json(direct.shift());
      });
      try {
        await assert.rejects(deliverLineEdit(replace), /Save confirmation was incomplete/);
        assert.equal(storage.get(key), JSON.stringify(replace));
        await assert.rejects(deliverLineEdit(replace), /Save confirmation was incomplete/);
        assert.equal(storage.get(key), JSON.stringify(replace));
        assert.deepEqual(await deliverLineEdit(replace), replaced);
        assert.equal(storage.has(key), false);
      } finally {
        storage.clear();
      }
    });

    const legacy = { name: "Opening", command: { dataset, line_id: "line", revision: 4, moves: ["e2e4"] } };
    for (const [name, entry, correct] of [["current", directEdit, routeEdited],
      ["predecessor", legacy, { id: "new-line", revision: 6 }]]) {
      await t.test(`${name} route editing requires a changed line and an advanced revision`, async sub => {
        const posted = [];
        const replies = [{ ...correct, id: entry.command.line_id }, { ...correct, revision: entry.command.revision }, correct];
        sub.mock.method(globalThis, "fetch", async (path, options) => {
          assert.equal(path, "/api/openings/edit");
          posted.push(JSON.parse(options.body));
          return Response.json(replies.shift());
        });
        try {
          for (let invalid = 0; invalid < 2; invalid++) {
            await assert.rejects(deliverLineEdit(entry), /Save confirmation was incomplete/);
            assert.equal(storage.get(key), JSON.stringify(entry));
          }
          assert.deepEqual(await deliverLineEdit(entry), correct);
          assert.deepEqual(posted, [entry.command, entry.command, entry.command]);
          assert.equal(storage.has(key), false);
        } finally {
          storage.clear();
        }
      });
    }

    await t.test("mounted status retains a removal until that command has a removal receipt", async sub => {
      const token = "c".repeat(64);
      const statusQueries = [];
      const notices = [];
      const saved = [];
      let receipt = replaced;
      sub.mock.method(globalThis, "fetch", async (path, options) => {
        if (path === "/api/openings/edit") {
          assert.deepEqual(JSON.parse(options.body), remove.command);
          return Response.json({ kind: "pending", command: token });
        }
        const url = new URL(path, "http://tempo.test");
        assert.equal(url.pathname, "/api/openings/edit/status");
        statusQueries.push(Object.fromEntries(url.searchParams));
        return Response.json({ kind: "saved", receipt });
      });
      const root = createRoot(document.querySelector("main"));
      function Status() {
        useLineEditStatus(remove, { onSaved: value => saved.push(value), onRead: value => notices.push(value),
          onRejected: error => assert.fail(error.message), onMissing: () => assert.fail("Missing staged edit") });
        return null;
      }
      try {
        const accepted = await deliverLineEdit(remove);
        assert.deepEqual(accepted, { kind: "pending", command: token });
        await act(async () => { root.render(createElement(Status, { key: "initial" })); });
        assert.deepEqual(notices, ["Save confirmation was incomplete."]);
        assert.deepEqual(saved, []);
        assert.equal(storage.get(key), JSON.stringify(remove));
        receipt = removed;
        await act(async () => { root.render(createElement(Status, { key: "recovered" })); });
        assert.deepEqual(saved, [removed]);
        assert.deepEqual(statusQueries, Array(2).fill({ dataset, command: token }));
        assert.equal(storage.has(key), false);
      } finally {
        await act(async () => { root.unmount(); });
        storage.clear();
      }
    });

    await t.test("retained route edits accept both direct predecessor receipt shapes", async sub => {
      const accepted = [{ id: "new-line", revision: 6 }, { id: "new-line", revision: 6, requeued: 3 }];
      const direct = [{ kind: "pending", command: "c".repeat(64) }, ...accepted];
      sub.mock.method(globalThis, "fetch", async (path, options) => {
        assert.equal(path, "/api/openings/edit");
        assert.deepEqual(JSON.parse(options.body), legacy.command);
        return Response.json(direct.shift());
      });
      try {
        await assert.rejects(deliverLineEdit(legacy), /Save confirmation was incomplete/);
        assert.equal(storage.get(key), JSON.stringify(legacy));
        for (const receipt of accepted) {
          assert.deepEqual(await deliverLineEdit(legacy), receipt);
          assert.equal(storage.has(key), false);
        }
      } finally {
        storage.clear();
      }
    });
  } finally {
    for (const [key, descriptor] of Object.entries(previous)) {
      if (descriptor) Object.defineProperty(globalThis, key, descriptor); else delete globalThis[key];
    }
  }
});

test("mounted Study continues after failed Mark and recovers Bury after an incomplete receipt", async t => {
  const { parseHTML } = await import("linkedom");
  const { act, createElement } = await import("react");
  const { createRoot } = await import("react-dom/client");
  const { Chess } = await import("chess.js");
  const uiDir = fileURLToPath(new URL(".", import.meta.url));
  const { document, window } = parseHTML("<html><body><main></main></body></html>");
  t.after(installBoardGeometry(window));
  window.matchMedia = () => ({ matches: true });
  let hidden = false;
  Object.defineProperty(document, "hidden", { get: () => hidden });
  const journal = new Map();
  const scope = ({ action }) => action.kind === "remove_tactic" ? "manage" : action.kind === "mark" ? "mark" : "study";
  const fakeGlobals = {
    window, document,
    HTMLElement: window.HTMLElement,
    IS_REACT_ACT_ENVIRONMENT: true,
    requestAnimationFrame: callback => setTimeout(callback, 0),
    cancelAnimationFrame: clearTimeout,
    getComputedStyle: () => ({ getPropertyValue: () => "" }),
    ResizeObserver: class { observe() {} disconnect() {} },
    studyTestJournal: {
      pending: (_, key = "study") => journal.get(key) ?? null,
      save: command => {
        const saved = journal.get(scope(command));
        assert.ok(!saved || JSON.stringify(saved) === JSON.stringify(command));
        journal.set(scope(command), command);
      },
      clear: command => { if (journal.get(scope(command))?.request === command.request) journal.delete(scope(command)); },
    },
  };
  const previous = Object.fromEntries(Object.keys(fakeGlobals).map(key => [key, globalThis[key]]));
  Object.assign(globalThis, fakeGlobals);
  const { outputFiles: [bundle] } = await build({
    stdin: { contents: `export { Study } from "./src/study.jsx"; export { Notifications } from "./src/notifications.jsx";`,
      resolveDir: uiDir },
    bundle: true, platform: "node", format: "cjs", external: ["react", "react-dom"],
    loader: { ".svg": "dataurl" }, write: false,
    plugins: [{
      name: "Study journal adapters",
      setup(plugin) {
        plugin.onResolve({ filter: /^\.\/(answer-journal|puzzle-journal)\.js$/ },
          args => ({ path: args.path, namespace: "fixture" }));
        plugin.onLoad({ filter: /journal\.js$/, namespace: "fixture" }, args => ({
          resolveDir: uiDir,
          contents: args.path.includes("answer")
            ? `export * from "./src/answer-journal.js";
               export const pendingCardAction = async (...args) => globalThis.studyTestJournal.pending(...args);
               export const saveCardAction = async command => globalThis.studyTestJournal.save(command);
               export const acknowledgeCardAction = async command => globalThis.studyTestJournal.clear(command);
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
  const module = { exports: {} };
  new Function("require", "module", "exports", bundle.text)(createRequire(import.meta.url), module, module.exports);
  const { Study, Notifications } = module.exports;
  const commands = [];
  const buries = [];
  const nextRequests = [];
  const titles = [];
  const removals = [];
  const analysisReads = [];
  const corrections = [];
  let withheld = false;
  let analysisBoards;
  let captureFeedbackReads = 0;
  const openingReads = [];
  const dataset = "test-dataset";
  const day = "2026-12-03";
  const card = {
    dataset, attempt: 21, kind: "tactic", title: "", color: "white",
    fen: "rnbqkbnr/pppppppp/8/8/8/8/PPPPPPPP/RNBQKBNR w KQkq - 0 1",
    legal: ["e2e4"], activity_mode: "single_answer", result: null, editable: true, study_day: day,
  };
  let rejectNextAnswer = false;
  let interruptNext = false;
  let rejectStaleBury = false;
  let accepted = card;
  let current = () => buries.length ? null : accepted;
  t.mock.method(globalThis, "fetch", async (path, options) => {
    const url = new URL(path, "http://tempo.test");
    if (url.pathname.startsWith("/api/openings/")) openingReads.push(path);
    switch (url.pathname) {
      case "/api/study": return Response.json(current());
      case "/api/context": return Response.json({ dataset });
      case "/api/study/next":
        nextRequests.push(JSON.parse(options.body));
        if (interruptNext) {
          interruptNext = false;
          throw new TypeError("Connection lost");
        }
        return Response.json({ ...card, attempt: analysisReads.length ? 23 : 22 });
      case "/api/study/opening-corrections": return Response.json({ state: "unavailable" });
      case "/api/study/counts": return Response.json({ dataset, day, reviews: 1, new: 0, captured: 1, games: 1, immediate: 2, preparing: false, opening_order: "standard" });
      case "/api/study/card-action": {
        const command = JSON.parse(options.body);
        if (command.action.kind === "remove_tactic") {
          removals.push(command);
          if (removals.length === 1) throw new TypeError("Removal receipt lost");
          return Response.json({ kind: "removed" });
        }
        if (command.action.kind === "bury") {
          buries.push(command);
          if (rejectStaleBury) return Response.json({ code: "stale_attempt" }, { status: 409 });
          return Response.json(buries.length === 1 ? { kind: "buried" } : { kind: "buried", until: "2026-12-04" });
        }
        commands.push(command);
        return Response.json({ error: "Writer temporarily busy" }, { status: 503 });
      }
      case "/api/study/card-analysis":
        analysisReads.push(Object.fromEntries(url.searchParams));
        if (withheld) return Response.json({dataset,withheld:true});
        if (analysisBoards) return Response.json({dataset,boards:analysisBoards});
        return Response.json({dataset,boards:[{color:"white",ply:0,route:{fen:card.fen,moves:["e2e4"]},
          editor:{kind:"tactic",card:"original",version:"issued",editable:true}}]});
      case "/api/study/answer-correction": {
        corrections.push(JSON.parse(options.body));
        const game = new Chess(card.fen);
        game.move("e4");
        return Response.json({step:1,fen:game.fen(),guide:null,playback:{before:card.fen,moves:["e2e4"]}});
      }
      case "/api/study/answer": {
        const command = JSON.parse(options.body);
        commands.push(command);
        if (rejectNextAnswer) {
          rejectNextAnswer = false;
          return Response.json({ code: "stale_attempt" }, { status: 409 });
        }
        if (command.attempt === 22 && command.played === null) return Response.json({
          rating:"Again", display_move:"e2e4",answers:["e2e4"],correction:{step:0,fen:card.fen,guide:"e2e4"}
        });
        const move = command.played || "e2e4";
        const result = { rating: "Again", display_move: move, answers: [move] };
        if (command.attempt === card.attempt) accepted = { ...card, result };
        return Response.json(result);
      }
      case "/api/study/tactic-title":
        return new Promise(resolve => titles.push({ address: Object.fromEntries(url.searchParams), signal: options.signal, resolve }));
      case "/api/openings/consistency/disclosure":
        return Response.json({ dataset: "test-dataset", disclosure_basis: "current" });
      case "/api/study/card-notes":
        return Response.json({ error: "Optional notes unavailable" }, { status: 503 });
      case "/api/study/tactic-feedback/23":
      case "/api/study/tactic-feedback/21":
        return Response.json(null);
      case "/api/move-glyphs/study/21":
        return Response.json(null);
      case "/api/move-glyphs/study/24":
        return Response.json({ move: [], played: ["white_better", "white_winning"] });
      case "/api/study/tactic-feedback/24":
        captureFeedbackReads += 1;
        return Response.json({ depth: 10, best: "f1h3", arrows: [],
          best_score: { kind: "centipawns", white: 652 }, game: {
            first_move: "d2d1", score: { kind: "centipawns", white: 200 },
          }, game_glyphs: ["white_better"], submitted_is_game: true });
      case "/api/study/notes/23/address":
      case "/api/study/notes/21/address":
      case "/api/study/notes/24/address":
        return Response.json({ code: "note_missing" }, { status: 404 });
      default: assert.fail("Unexpected Study request " + path);
    }
  });
  const root = createRoot(document.querySelector("main"));
  const button = name => [...document.querySelectorAll("button")].find(element => element.textContent === name);
  const click = name => button(name).dispatchEvent(new window.Event("click", { bubbles: true }));
  try {
    const sounds = { play() {}, cancel() {} };
    const showStudy = props => act(async () => {
      root.render(createElement(Notifications, null, createElement(Study, { sounds, onEditCard() {}, ...props })));
    });
    const analysis = () => [...document.querySelectorAll("a")].find(link => link.textContent === "Analyze on Lichess");
    function exportedGame(color) {
      const link = analysis();
      assert.ok(link, "accepted tactic shows Analyze on Lichess");
      assert.equal(link.getAttribute("target"), "_blank");
      assert.equal(link.getAttribute("rel"), "noopener noreferrer");
      const url = new URL(link.getAttribute("href"));
      assert.equal(url.origin, "https://lichess.org");
      assert.equal(url.searchParams.get("color"), color);
      assert.match(url.pathname, /^\/analysis\/pgn\//);
      const game = new Chess();
      game.loadPgn(decodeURIComponent(url.pathname.slice("/analysis/pgn/".length)));
      return game;
    }
    await showStudy();
    assert.match(document.querySelector(".study-queue-summary").textContent,
      /0 new · 1 review\s*· 1 captured puzzle · 1 game puzzle/);
    assert.equal(analysis(), undefined, "blind Study has no outbound analysis link");
    assert.ok(button("Edit"), "editor availability comes from the issued card");
    assert.equal(titles.length, 0, "blind Study does not request a tactic title");
    await act(async () => { click("Mark"); });
    assert.equal(commands[0].action.kind, "mark");
    assert.equal(button("Reveal answer").disabled, false);
    assert.ok(button("Retry Mark"));
    await act(async () => { click("Reveal answer"); });
    assert.equal(commands[1].attempt, 21);
    assert.deepEqual(exportedGame("white").history(), ["e4"]);
    assert.match(document.querySelector("main").textContent, /Again/);
    assert.ok(button("Edit"), "optional notes failure leaves Edit available");
    assert.deepEqual(titles.map(({ address }) => address), [{ dataset, attempt: "21" }]);
    assert.match(document.querySelector("main").textContent, /Tactic/);
    assert.equal(button("Next card").disabled, false, "a pending title does not gate Next");
    await act(async () => { titles[0].resolve(Response.json({ code: "view_unavailable" }, { status: 503 })); });
    assert.equal(button("Next card").disabled, false, "a failed title does not gate Next");
    await act(async () => {
      hidden = true;
      document.dispatchEvent(new window.Event("visibilitychange"));
    });
    assert.equal(titles.length, 1, "hidden feedback makes no title request");
    await act(async () => {
      hidden = false;
      document.dispatchEvent(new window.Event("visibilitychange"));
    });
    assert.equal(titles.length, 2, "returning to visible feedback retries the optional title");
    await act(async () => { click("Bury"); });
    assert.equal(buries.length, 1);
    assert.deepEqual(nextRequests, [], "an incomplete Bury receipt must not request the next card");
    assert.deepEqual(journal.get("study"), buries[0]);
    assert.match(document.querySelector("main").textContent, /Retry the saved request/);
    await act(async () => { root.render(null); });
    await showStudy();
    assert.deepEqual(buries, [buries[0], buries[0]], "remount retries the exact Bury command");
    assert.deepEqual(nextRequests, [{ dataset, after: null }]);
    assert.equal(journal.has("study"), false);
    assert.ok(button("Reveal answer"), "Study shows the next card only after a complete Bury receipt");
    assert.equal(titles[1].signal.aborted, true);
    await act(async () => { titles[1].resolve(Response.json("Late title for attempt 21")); });
    assert.doesNotMatch(document.querySelector("main").textContent, /Late title/);
    assert.equal(titles.length, 2, "the next blind tactic makes no title request");

    const confirmations = commands.filter(command => command.attempt === 21 && !command.action);
    const fen = "5k2/p4ppp/8/1Pp1q3/2Pp2n1/1B5P/1P2QP2/4R1K1 b - - 0 1";
    const board = new Chess(fen);
    const legal = board.moves({ verbose: true }).map(move => move.lan);
    board.move("Qh2+");
    board.move("Kf1");
    const result = { rating: "Again" };
    const puzzle = {
      dataset, play: 7, puzzle: "fixture-puzzle", step: 2, mode: "study",
      color: "black", fen: board.fen(), legal: [], last_move: "g1f1",
      result, solution: { fen, moves: ["e5h2", "g1f1", "h2h3"] },
    };
    const fullLine = { ...card, attempt: 23, activity_mode: "full_line", fen, legal, color: "black", puzzle };
    const remount = async props => {
      await act(async () => { root.render(null); });
      await showStudy(props);
    };
    current = () => ({ ...fullLine, puzzle: { ...puzzle, result: null, solution: null,
      legal: board.moves({ verbose: true }).map(move => move.lan) } });
    await remount();
    assert.ok(button("Reveal answer"));
    assert.equal(analysis(), undefined, "blind full-line Study has no outbound analysis link");

    current = () => fullLine;
    await remount();
    const exported = exportedGame("black");
    assert.equal(exported.getHeaders().FEN, fen);
    assert.deepEqual(exported.history(), ["Qh2+", "Kf1", "Qxh3+"], "the link starts at the issued root and includes the full solution");
    assert.equal(exported.getHeaders().Event, "?", "the export carries no private title");

    const fullLineLink = analysis().getAttribute("href");
    current = () => ({ ...fullLine, title: "Private title" });
    await remount();
    assert.equal(analysis().getAttribute("href"), fullLineLink);

    current = () => ({ ...fullLine, puzzle: {
      ...puzzle, solution: { fen, moves: ["e5h2", "g1f1", "h2h1"] },
    } });
    await remount();
    const mate = exportedGame("black");
    assert.deepEqual(mate.history(), ["Qh2+", "Kf1", "Qh1#"]);
    assert.equal(mate.isCheckmate(), true);

    await showStudy({ overlayOpen: true });
    assert.equal(analysis(), undefined, "covered feedback hides the external link");
    await remount({ showLichessAnalysis: false });
    assert.equal(analysis(), undefined, "the private profile keeps its result without the external link");
    assert.ok(button("Next card"));
    assert.deepEqual(commands.filter(command => !command.action), confirmations,
      "rendering analysis links sends no extra Answer");
    assert.deepEqual(nextRequests, [{ dataset, after: null }], "analysis never advances Study");

    const longMoves = Array.from({ length: 256 }, () => ["g1f3", "g8f6", "f3g1", "f6g8"]).flat();
    const initial = new Chess();
    current = () => ({ ...fullLine, fen: initial.fen(), legal: ["g1f3"], color: "white", puzzle: {
      ...puzzle, fen: initial.fen(), step: 0, color: "white", last_move: null,
      solution: { fen: initial.fen(), moves: longMoves },
    } });
    await remount();
    assert.equal(analysis(), undefined, "oversized PGN is not truncated into an inline link");
    const links = [...document.querySelectorAll("a")];
    const startingPosition = links.find(link => link.textContent === "Analyze starting position on Lichess");
    const positionUrl = new URL(startingPosition.getAttribute("href"));
    assert.equal(decodeURIComponent(positionUrl.pathname), `/analysis/standard/${initial.fen()}`);
    const download = links.find(link => link.textContent === "Download full puzzle PGN");
    const downloaded = new Chess();
    downloaded.loadPgn(decodeURIComponent(download.getAttribute("href").split(",")[1]));
    assert.deepEqual(downloaded.history({ verbose: true }).map(move => move.lan), longMoves);

    await t.test("pawn promotion shows board icons and submits only the chosen move", async () => {
      for (const [color, fen, move] of [
        ["white", "7k/P7/8/8/8/8/8/7K w - - 0 1", "a7a8"],
        ["black", "7k/8/8/8/8/8/2p5/1R5K b - - 0 1", "c2b1"],
      ]) {
        const legal = ["q", "r", "b", "n"].map(role => move + role);
        current = () => ({ ...card, fen, color, legal });
        await remount();
        const chessboard = () => document.querySelector(".tempo-board");
        const open = () => act(async () => {
          playBoardMove(window, chessboard(), move);
          await new Promise(resolve => setTimeout(resolve, 5));
        });
        const picker = () => chessboard().closest(".board-shell").querySelector('[aria-label="Piece to promote to"]');
        const answers = () => commands.filter(command => "played" in command);
        const submitted = answers().length;
        await open();
        assert.ok(picker(), "promotion choices are over the board");
        assert.equal(document.querySelector(".study-panel .promotion"), null);
        const icons = () => [...picker().querySelectorAll("button[aria-label]")];
        assert.deepEqual(icons().map(node => node.getAttribute("aria-label")), ["Queen", "Rook", "Bishop", "Knight"]);
        const issuedSet = chessboard().closest(".board-shell").dataset.set;
        assert.ok(issuedSet);
        assert.ok(icons().every(node => node.querySelector(".promotion-icon")?.dataset.set === issuedSet));
        assert.deepEqual(icons().map(node => node.querySelector(".promotion-icon")?.getAttribute("data-piece")),
          ["queen", "rook", "bishop", "knight"].map(role => `${color}-${role}`));
        await act(async () => {
          pressBoardKey(window, icons()[0], "f");
          pressBoardKey(window, chessboard(), "ArrowRight", { shiftKey: true });
        });
        assert.equal(chessboard().dataset.orientation, color);
        assert.equal(answers().length, submitted);
        await act(async () => pressBoardKey(window, icons()[0], "Escape"));
        assert.equal(picker(), null);
        assert.equal(answers().length, submitted);
        await remount();
        await open();
        await act(async () => icons()[3].dispatchEvent(new window.Event("click", { bubbles: true })));
        assert.equal(picker(), null);
        assert.deepEqual(answers().slice(submitted), [{ dataset, attempt: card.attempt, played: move + "n" }]);
      }
    });

    await t.test("Study keeps its confirmed board locked until Current recovers", async () => {
      current = () => card;
      await remount();
      const board = document.querySelector(".tempo-board");
      const before = commands.length;
      const beforeNext = nextRequests.length;
      rejectNextAnswer = true;
      current = () => {
        current = () => card;
        throw new TypeError("Connection lost");
      };
      await act(async () => click("Reveal answer"));
      assert.match(document.querySelector("main").textContent, /Reconnecting to Study/);
      assert.equal(document.querySelector(".tempo-board"), board);
      assert.equal(document.querySelector("[data-board-playable]"), null);
      assert.equal(button("Reveal answer").disabled, true);
      await act(async () => { await new Promise(resolve => setTimeout(resolve, 350)); });
      assert.ok(document.querySelector("[data-board-playable]"));
      assert.equal(button("Reveal answer").disabled, false);
      assert.equal(commands.length, before + 1);
      assert.equal(nextRequests.length, beforeNext);

      await act(async () => click("Reveal answer"));
      interruptNext = true;
      await act(async () => click("Next card"));
      assert.equal(button("Retry next card"), undefined);
      await act(async () => { await new Promise(resolve => setTimeout(resolve, 200)); });
      assert.deepEqual(nextRequests.slice(beforeNext), Array(2).fill({ dataset, after: card.attempt }));
      assert.equal(commands.length, before + 2, "retrying Next cannot replay an accepted Answer");
    });

    await t.test("online recovery after a rejected Bury retries only Current", async () => {
      current = () => card;
      await remount();
      const before = buries.length;
      let reads = 0;
      const exhausted = Promise.withResolvers();
      const successor = { ...card, attempt: card.attempt + 1, color: "black" };
      current = () => {
        reads += 1;
        if (reads === 4) exhausted.resolve();
        if (reads <= 4) throw new TypeError("Connection lost");
        return successor;
      };
      rejectStaleBury = true;
      await act(async () => click("Bury"));
      await act(async () => { await exhausted.promise; });
      assert.match(document.querySelector("main").textContent, /Study can’t reconnect/);
      assert.equal(buries.length, before + 1);
      await act(async () => window.dispatchEvent(new window.Event("online")));
      assert.equal(buries.length, before + 1, "online must not resend a definitively rejected Bury");
      assert.equal(reads, 5);
      assert.equal(document.querySelector(".tempo-board").dataset.orientation, "black");
      assert.equal(button("Reveal answer").disabled, false);
      rejectStaleBury = false;
    });

    const captureFen = "r1b1k1nr/p1p2p1p/1p1pp1p1/8/8/2NQ3q/PPPK1P2/4RB2 w kq - 0 28";
    const missedCapture = { ...card, attempt: 24, fen: captureFen,
      legal: new Chess(captureFen).moves({ verbose: true }).map(move => move.lan) };
    const studyText = () => document.querySelector("main").textContent;
    current = () => missedCapture;
    await remount();
    assert.ok(button("Reveal answer"));
    assert.doesNotMatch(studyText(), /Bxh3|Qxh3|Engine preference/);
    assert.equal(captureFeedbackReads, 0);
    // This remount also retries the retained Mark. Deliver its disclosure
    // hint separately so initial hydration and revalidation have exact budgets.
    const receivers = new Set();
    const hints = [];
    const channel = globalThis.BroadcastChannel;
    globalThis.BroadcastChannel = class {
      constructor(name) { this.name = name; receivers.add(this); }
      postMessage() { if (this.name === "tempo-opening-disclosure") hints.push(this.name); }
      close() { receivers.delete(this); }
    };
    t.after(() => { globalThis.BroadcastChannel = channel; });
    current = () => ({ ...missedCapture, result: { rating: "Again", display_move: "f1h3",
      answers: ["f1h3", "d3h3"], played_in_game: "d2d1" } });
    await remount();
    assert.match(studyText(), /Answer: Bxh3 or Qxh3/);
    assert.match(studyText(), /Engine preference · Bxh3 · \+6\.52/);
    const submitted = [...document.querySelectorAll("p.feedback")].find(row => row.textContent.includes("Played in Study"));
    assert.deepEqual([...submitted.querySelectorAll("img")].map(node => node.alt), ["White is winning"]);
    assert.equal(captureFeedbackReads, 1);
    assert.deepEqual(hints, ["tempo-opening-disclosure"]);
    await act(async () => {
      for (const peer of receivers) if (peer.name === hints[0]) peer.onmessage?.({data:null});
    });
    globalThis.BroadcastChannel = channel;
    assert.equal(captureFeedbackReads, 2);
    assert.deepEqual(openingReads, [], "accepted puzzle feedback never queries Openings");
    assert.match(studyText(), /Engine preference · Bxh3 · \+6\.52/);
    await t.test("analysis requires a confirmed miss and retains the completed address after Next", async () => {
      current=()=>({...card,attempt:22});
      await remount();
      const before=commands.length;
      window.confirm=()=>false;
      await act(async()=>click("Analyze this card"));
      assert.equal(commands.length,before);
      assert.deepEqual(analysisReads,[]);
      window.confirm=()=>true;
      await act(async()=>click("Analyze this card"));
      assert.equal(commands.length,before+1);
      assert.equal(commands.at(-1).attempt,22);
      assert.equal(commands.at(-1).played,null);
      assert.deepEqual(analysisReads,[{dataset,kind:"tactic",id:"22"}]);
      assert.ok(document.querySelector('[aria-label="Study card analysis"] .board-shell'));
      await act(async()=>click("Back to Study"));
      assert.equal(commands.length,before+1);
      assert.equal(button("Next card"),undefined);
      assert.match(studyText(),/Correct the move: e4/);
      assert.deepEqual(corrections,[]);
      await act(()=>new Promise(resolve=>setTimeout(resolve,850)));
      await act(async()=>{
        playBoardMove(window,document.querySelector(".tempo-board"),"e2e4");
        await new Promise(resolve=>setTimeout(resolve,30));
      });
      assert.deepEqual(corrections,[{dataset,activity:22,step:0,played:"e2e4"}]);
      await act(()=>new Promise(resolve=>setTimeout(resolve,1600)));
      assert.ok(button("Next card"), "a completed correction still waits for Next");
      await act(async()=>click("Next card"));
      assert.ok(button("Analyze last card"));
      await act(async()=>click("Analyze last card"));
      assert.equal(analysisReads.at(-1).id,"22");
      assert.equal(commands.length,before+1);
      assert.ok(document.querySelector('[aria-label="Study card analysis"] .board-shell'));
      await act(async()=>{hidden=true;document.dispatchEvent(new window.Event("visibilitychange"));});
      assert.equal(document.querySelector('[aria-label="Study card analysis"]'),null);
      withheld=true;
      await act(async()=>{hidden=false;document.dispatchEvent(new window.Event("visibilitychange"));});
      assert.ok(button("Give up and analyze"));
      assert.equal(document.querySelector('[aria-label="Study card analysis"]'),null);
      assert.equal(commands.length,before+1);
    });

    await t.test("analysis mounts for full lines, opening Study and both comparison sides",async()=>{
      withheld=false;
      const edits=[];
      const before=commands.length;
      const mount=async (exercise,boards,expected)=>{
        current=()=>exercise;
        analysisBoards=boards;
        await remount({onEditCard:target=>edits.push(target)});
        assert.ok(button("Analyze this card"),studyText());
        await act(async()=>click("Analyze this card"));
        assert.deepEqual(analysisReads.at(-1),{dataset,...expected});
        assert.ok(document.querySelector('[aria-label="Study card analysis"] .board-shell'));
      };
      await mount(fullLine,[{color:"black",route:puzzle.solution,ply:2}],{kind:"tactic",id:"23"});
      assert.equal(document.querySelector('[aria-label="Study card analysis"] .tempo-board').dataset.orientation,"black");
      const setup=new Chess();
      const positions=[setup.fen()];
      setup.move("Nf3");setup.move("Nf6");
      positions.push(setup.fen());
      const boards=positions.map((fen,i)=>({color:"white",route:{fen,moves:[i?"d2d4":"e2e4"]},ply:0,
        repertoire_id:"book",editor:{kind:"opening",card:"reply"+i,version:"immutable",editable:true}}));
      await mount({...card,attempt:31,kind:"opening",activity_mode:"opening_line",
        legal:new Chess().moves({verbose:true}).map(move=>move.lan),opening:{run:31,revision:0,prompts:1,index:0,
          phase:"prompt",role:"teach",guide:"e2e4",feedback:null,assessment:null}},[boards[0]],{kind:"opening",id:"31",revision:"0"});
      await act(async()=>click("Edit"));
      assert.deepEqual(edits.at(-1).analysisRef,{dataset,kind:"opening",id:31,revision:0},
        "an edit opened from issued analysis keeps the original authority");
      assert.equal(edits.at(-1).card,"reply0");
      const contrast={id:32,revision:1,practice:false,color:"white",phase:"correction",passed:false,
        boards:boards.map(({route})=>({fen:route.fen,legal:route.moves,answer:route.moves[0],
          surrendered:true,correct:false,corrected:false,confused:false}))};
      await mount({dataset,attempt:32,activity_mode:"contrast",contrast},boards,{kind:"contrast",id:"32"});
      await act(async()=>click("Position B"));
      await act(async()=>click("Delete"));
      assert.deepEqual(edits.at(-1),{...boards[1].editor,dataset,fromAnalysis:true,kind:"delete_opening"});
      const complete = { ...contrast, phase: "complete", revision: 2,
        boards: contrast.boards.map(board => ({ ...board, corrected: true })) };
      current = () => ({ dataset, attempt: 32, activity_mode: "contrast", contrast: complete });
      await remount();
      const next = button("Continue");
      assert.ok(next && !next.disabled);
      await act(async () => click("Analyze this card"));
      const layer = next.closest("[inert]");
      assert.ok(layer);
      assert.equal(layer.hasAttribute("hidden"), false, "Core needs layout while finishing the comparison arrows");
      assert.equal(layer.getAttribute("aria-hidden"), "true");
      assert.equal(layer.style.visibility, "hidden");
      assert.equal(layer.style.position, "absolute");
      assert.equal(layer.style.width, "100%");
      assert.equal(layer.style.overflow, "clip");
      assert.equal(next.disabled, true);
      await act(async () => click("Back to Study"));
      assert.ok(next === button("Continue") && !next.disabled);
      assert.equal(next.closest("[inert]"), null);
      // This fixture retains a failed Mark across remounts. Only that exact command may retry.
      for (const command of commands.slice(before)) assert.deepEqual(command,commands[0]);
    });

    await t.test("analysis recovers only its own removal after retirement and a lost receipt", async () => {
      current = () => fullLine;
      const board = { color: "black", route: puzzle.solution, ply: 2 };
      const target = { card: "personal", version: "issued" };
      analysisBoards = [{ ...board, editor: { kind: "tactic", ...target, editable: true } }];
      window.confirm = () => true;
      await remount();
      await act(async () => click("Analyze this card"));
      await act(async () => click("Delete"));
      assert.equal(removals.length, 1);
      assert.deepEqual(removals[0], { dataset, request: journal.get("manage").request,
        action: { kind: "remove_tactic", target } });
      await act(async () => click("Back to Study"));
      analysisBoards = [board];
      current = () => ({ ...fullLine, attempt: 21 });
      await remount();
      await act(async () => click("Analyze this card"));
      assert.ok(document.querySelector('[aria-label="Study card analysis"] .board-shell'));
      assert.equal(removals.length, 1);
      current = () => fullLine;
      await remount();
      await act(async () => click("Analyze this card"));
      const recovery = document.querySelector('[aria-label="Card analysis"]');
      const retry = [...(recovery?.querySelectorAll("button") ?? [])].find(node => node.textContent === "Retry");
      assert.ok(retry, "the saved removal must remain recoverable without editor metadata");
      await act(async () => retry.click());
      assert.deepEqual(removals, [removals[0], removals[0]]);
      assert.equal(journal.has("manage"), false);
      assert.ok(button("Analyze this card"));
    });
  } finally {
    await act(async () => { root.unmount(); });
    for (const [key, value] of Object.entries(previous)) {
      if (value === undefined) delete globalThis[key]; else globalThis[key] = value;
    }
  }
});

test("Marked cards resumes a recovered tactic replacement through its editor without displaying the draft", async t => {
  const { parseHTML } = await import("linkedom");
  const { act, createElement, useState } = await import("react");
  const { createRoot } = await import("react-dom/client");
  const uiDir = fileURLToPath(new URL(".", import.meta.url));
  const { document, window } = parseHTML("<html><body><main></main></body></html>");
  window.matchMedia = () => ({ matches: true });
  const cleared = [];
  const fakeGlobals = { window, document, IS_REACT_ACT_ENVIRONMENT: true,
    clearTestDraft: command => cleared.push(command.request) };
  const previous = Object.fromEntries(Object.keys(fakeGlobals).map(key => [key, globalThis[key]]));
  Object.assign(globalThis, fakeGlobals);
  const target = { dataset: "test-dataset", card: "old-puzzle", version: "original" };
  const draft = "1. e4 e5 2. Nf3";
  const { outputFiles: [bundle] } = await build({
    absWorkingDir: uiDir,
    stdin: { contents: `export { MarkedCards } from "./src/marked_cards.jsx";
      export { PersonalTacticEditor } from "./src/card_editors.jsx";`, resolveDir: uiDir }, bundle: true,
    platform: "node", format: "cjs", external: ["react", "react-dom"], loader: { ".svg": "dataurl" },
    write: false,
    plugins: [{
      name: "Saved tactic draft fixture",
      setup(plugin) {
        plugin.onResolve({ filter: /^\.\/answer-journal\.js$/ },
          () => ({ path: "journal", namespace: "fixture" }));
        plugin.onLoad({ filter: /^journal$/, namespace: "fixture" }, () => ({
          resolveDir: uiDir,
          contents: `export * from "./src/answer-journal.js";
            export const saveCardAction = async () => {};
            export const acknowledgeCardAction = async command => globalThis.clearTestDraft(command);
            export const pendingCardAction = async (_, scope) => scope === "manage" ? ({
              dataset: ${JSON.stringify(target.dataset)}, request: "recovered-request",
              action: { kind: "replace_tactic", target: ${JSON.stringify({ card: target.card, version: target.version })}, name: "Saved draft", pgn: ${JSON.stringify(draft)} },
            }) : null;`,
        }));
      },
    }],
  });
  const module = { exports: {} };
  new Function("require", "module", "exports", bundle.text)(createRequire(import.meta.url), module, module.exports);
  const requests = [];
  const replacementPosts = [];
  t.mock.method(globalThis, "fetch", async (path, options) => {
    const url = new URL(path, "http://tempo.test");
    if (url.pathname === "/api/study/marked") return Response.json([]);
    requests.push(url.pathname);
    const body = JSON.parse(options.body);
    if (url.pathname === "/api/study/card-action") {
      assert.equal(body.action.kind, "open_authoring");
      assert.equal(body.action.authorization, "authoring-token");
      return Response.json({ kind: "review" });
    }
    assert.equal(url.pathname, "/api/tactics/replace");
    replacementPosts.push(body);
    if (replacementPosts.length === 1) {
      return Response.json({ code: "capture_setup_mismatch", error: "The solver would play e4 e5." }, { status: 503 });
    }
    if (replacementPosts.length === 2) {
      return Response.json({ code: "card_answer_hidden", error: "End the active exercise to continue.",
        activity: { kind: "tactic", attempt: 2 }, authorization: "authoring-token" }, { status: 409 });
    }
    return Response.json({ kind: "replaced", target: { card: "new-puzzle", version: "new-version" } });
  });
  const root = createRoot(document.querySelector("main"));
  const button = name => [...document.querySelectorAll("button")].find(element => element.textContent === name);
  const click = name => act(async () => { button(name).dispatchEvent(new window.Event("click", { bubbles: true })); });
  let saved = 0;
  function Recovery() {
    const [editing, setEditing] = useState(null);
    return editing
      ? createElement(module.exports.PersonalTacticEditor, { target: editing, onSaved: () => saved++ })
      : createElement(module.exports.MarkedCards, { dataset: target.dataset, onEdit: detail => {
        assert.deepEqual(Object.keys(detail).sort(), ["kind", "target"]);
        assert.equal(detail.kind, "tactic");
        assert.deepEqual(detail.target, { card: target.card, version: target.version });
        setEditing({ ...detail.target, dataset: target.dataset });
      } });
  }
  try {
    await act(async () => { root.render(createElement(Recovery)); });
    await click(button("Resume puzzle edit") ? "Resume puzzle edit" : "Retry saved card change");
    assert.deepEqual(requests, [], "opening the recovered editor neither posts a draft nor reads the solution");
    assert.equal(document.querySelector("textarea"), null);
    assert.doesNotMatch(document.querySelector("main").textContent, /e4 e5/);
    assert.ok(button("Retry saved change"));
    assert.ok(!button("End exercise and open editor"));
    await click("Retry saved change");
    assert.deepEqual(requests, ["/api/tactics/replace"]);
    assert.doesNotMatch(document.querySelector("main").textContent, /e4 e5/);
    await click("Retry saved change");
    assert.deepEqual(cleared, [], "the unaccepted draft remains in the journal during disclosure");
    await click("End exercise and open editor");
    await click("Retry saved change");
    assert.deepEqual(requests, ["/api/tactics/replace", "/api/tactics/replace", "/api/study/card-action", "/api/tactics/replace"]);
    assert.equal(replacementPosts[0].pgn, draft);
    assert.deepEqual(replacementPosts, Array(3).fill(replacementPosts[0]));
    assert.equal(cleared.filter(request => request === "recovered-request").length, 1);
    assert.equal(saved, 1);
    assert.equal(document.querySelector("textarea"), null);
    assert.doesNotMatch(document.querySelector("main").textContent, /e4 e5/);
  } finally {
    await act(async () => { root.unmount(); });
    for (const [key, value] of Object.entries(previous)) {
      if (value === undefined) delete globalThis[key]; else globalThis[key] = value;
    }
  }
});

test("marked notes draw and save by position with exact recovery and revision conflict handling", async t => {
  const { parseHTML } = await import("linkedom");
  const { act, createElement } = await import("react");
  const { createRoot } = await import("react-dom/client");
  const uiDir = fileURLToPath(new URL(".", import.meta.url));
  const { document, window } = parseHTML("<html><body><main></main></body></html>");
  window.matchMedia = () => ({ matches: true });
  window.HTMLElement.prototype.getBoundingClientRect = () =>
    ({ left: 0, top: 0, width: 512, height: 512, right: 512, bottom: 512 });
  const fakeGlobals = {
    window, document,
    HTMLElement: window.HTMLElement,
    IS_REACT_ACT_ENVIRONMENT: true,
    requestAnimationFrame: callback => setTimeout(callback, 0),
    cancelAnimationFrame: clearTimeout,
    getComputedStyle: () => ({ getPropertyValue: () => "" }),
    ResizeObserver: class { observe() {} disconnect() {} },
  };
  const previous = Object.fromEntries(Object.keys(fakeGlobals).map(key => [key, globalThis[key]]));
  Object.assign(globalThis, fakeGlobals);
  const { outputFiles: [bundle] } = await build({
    absWorkingDir: uiDir, entryPoints: ["src/marked_cards.jsx"], bundle: true,
    platform: "node", format: "cjs", external: ["react", "react-dom"], loader: { ".svg": "dataurl" },
    write: false,
    plugins: [{
      name: "Marked notes journal fixture",
      setup(plugin) {
        plugin.onResolve({ filter: /^\.\/answer-journal\.js$/ },
          () => ({ path: "journal", namespace: "fixture" }));
        plugin.onLoad({ filter: /^journal$/, namespace: "fixture" }, () => ({
          resolveDir: uiDir,
          contents: `export * from "./src/answer-journal.js";
            export const saveCardAction = async () => {};
            export const acknowledgeCardAction = async () => {};
            export const pendingCardAction = async () => null;`,
        }));
      },
    }],
  });
  const module = { exports: {} };
  new Function("require", "module", "exports", bundle.text)(createRequire(import.meta.url), module, module.exports);
  const target = { card: "marked-card", version: "card-version" };
  const route = { fen: "rnbqkbnr/pppppppp/8/8/8/8/PPPPPPPP/RNBQKBNR w KQkq - 0 1", moves: ["e2e4"] };
  const mark = { id: 1, title: "Marked puzzle", current: true };
  const original = { explanation: "Original explanation", annotation: "Previously saved text", shapes: [] };
  const remote = { ...original, explanation: "Other tab saved an explanation" };
  let persisted = { revision: 0, notes: original };
  let blind = false;
  let loseNextReceipt = false;
  const accepted = new Map();
  const submissions = [];
  t.mock.method(globalThis, "fetch", async (path, options) => {
    const url = new URL(path, "http://tempo.test");
    if (url.pathname === "/api/openings/consistency/disclosure") return Response.json({ dataset: "test-dataset", disclosure_basis: "current" });
    if (url.pathname === "/api/study/marked") return Response.json([mark]);
    if (url.pathname === "/api/study/marked/card") {
      if (blind) return Response.json({ code: "card_answer_hidden", error: "Blind exercise",
        activity: { kind: "tactic", attempt: 8 }, authorization: "marked-view-token" }, { status: 409 });
      return Response.json({ target, route, title: mark.title, kind: "tactic", saved_notes: persisted });
    }
    assert.equal(url.pathname, "/api/study/card-action");
    const { action, request } = JSON.parse(options.body);
    if (action.kind === "review") {
      assert.deepEqual(action, { kind: "review", mark: mark.id,
        activity: { kind: "tactic", attempt: 8 }, authorization: "marked-view-token" });
      blind = false;
      return Response.json({ kind: "review" });
    }
    assert.equal(action.kind, "annotate");
    assert.deepEqual(action.target, target);
    submissions.push({ action, request });
    if (accepted.has(request)) return Response.json(accepted.get(request));
    if (action.revision !== persisted.revision) return Response.json({ code: "stale_card_version",
      error: "The card changed. Reopen it before making changes." }, { status: 409 });
    persisted = { revision: persisted.revision + 1, notes: action.notes };
    const receipt = { kind: "annotated", revision: persisted.revision };
    accepted.set(request, receipt);
    if (loseNextReceipt) {
      loseNextReceipt = false;
      throw new TypeError("Connection lost after save");
    }
    return Response.json(receipt);
  });
  const root = createRoot(document.querySelector("main"));
  const button = name => [...document.querySelectorAll("button")].find(element => element.textContent === name);
  const click = name => act(async () => { button(name).dispatchEvent(new window.Event("click", { bubbles: true })); });
  function mouse(type, square, button = 2, modifiers = {}) {
    const event = new window.Event(type, { bubbles: true, cancelable: true });
    Object.assign(event, {
      clientX: ("abcdefgh".indexOf(square[0]) + 0.5) * 64,
      clientY: (8.5 - Number(square[1])) * 64,
      button, buttons: type === "mouseup" ? 0 : button === 2 ? 2 : 1, isTrusted: true, ...modifiers,
    });
    document.querySelector("cg-board").dispatchEvent(event);
  }
  const draw = (from, to = from, button = 2, modifiers) => act(async () => {
    mouse("mousedown", from, button, modifiers);
    mouse("mouseup", to, button, modifiers);
  });
  const boardShapes = async () => {
    await new Promise(resolve => requestAnimationFrame(resolve));
    return [...document.querySelectorAll(".cg-shapes > g circle, .cg-shapes > g path[filter]")].map(shape => shape.localName);
  };
  try {
    await act(async () => { root.render(createElement(module.exports.MarkedCards, { dataset: "test-dataset" })); });
    await click("Marked puzzle");
    assert.equal(document.querySelector("textarea").defaultValue, original.explanation);
    assert.equal(document.querySelectorAll("textarea").length, 1);
    assert.equal(document.querySelector('[aria-label="Previous annotation"] p').textContent, original.annotation);
    await draw("e2");
    await draw("a3", "a3", 0);
    await draw("e4", "e4", 0);
    for (const hidden of [true, false]) await act(async () => {
      document.hidden = hidden;
      document.dispatchEvent(new window.Event("visibilitychange"));
    });
    assert.deepEqual(await boardShapes(), ["circle"], "authorized return restores unsaved markings");
    persisted = { revision: 1, notes: remote };
    await click("Save notes");
    assert.equal(submissions[0].action.revision, 0);
    assert.deepEqual(submissions[0].action.notes.shapes, [{ ply: 0, orig: "e2", dest: null }]);
    assert.deepEqual(submissions[0].action.notes.shapes, [{ ply: 0, orig: "e2", dest: null }]);
    assert.deepEqual(await boardShapes(), ["circle"], "a conflict keeps the local draft until explicit reload");
    await click(button("Reload saved notes") ? "Reload saved notes" : "Reload");
    assert.deepEqual(await boardShapes(), []);
    await draw("e2");
    await act(async () => { mouse("mousedown", "h8"); });
    await click("Next position");
    await act(async () => { mouse("mouseup", "h8"); });
    await draw("e4", "a3", 2, { altKey: true });
    await act(async () => { mouse("mousedown", "b6"); });
    loseNextReceipt = true;
    await click("Save notes");
    mouse("mouseup", "b6");
    await click("Retry saved action");
    assert.deepEqual(submissions[2], submissions[1], "retry delivers the original request and draft");
    assert.equal(submissions[1].action.revision, 1, "reload uses the revision just read from the server");
    const highlight = { ply: 0, orig: "e2", dest: null };
    const arrow = { ply: 1, orig: "e4", dest: "a3" };
    assert.deepEqual(persisted, { revision: 2, notes: { ...remote, shapes: [highlight, arrow] } });
    assert.equal(document.querySelector("textarea").defaultValue, remote.explanation);
    assert.match(document.querySelector("main").textContent, /Notes saved/);
    await click("Back to marked cards");
    await click("Marked puzzle");
    assert.deepEqual(await boardShapes(), ["circle"]);
    await click("Next position");
    assert.deepEqual(await boardShapes(), ["path"]);
    await draw("e4", "a3");
    await click("Save notes");
    assert.equal(submissions[3].action.revision, 2);
    assert.deepEqual(persisted, { revision: 3, notes: { ...remote, shapes: [highlight] } });

    const manyMarks = ["8", "7", "6", "5"].flatMap(rank =>
      [..."abcdefgh"].map(file => ({ ply: 0, orig: file + rank, dest: null })));
    persisted = { revision: 4, notes: { ...remote, shapes: manyMarks } };
    await click("Back to marked cards");
    await click("Marked puzzle");
    assert.match(document.querySelector("main").textContent, /This card has 32 markings/);
    await draw("e2");
    assert.equal((await boardShapes()).length, 32);
    await draw("a8");
    await click("Save notes");
    assert.deepEqual(persisted.notes.shapes, manyMarks.slice(1));

    persisted = { revision: 6, notes: remote };
    blind = true;
    await click("Save notes");
    await click("Reload saved notes");
    assert.ok(!document.querySelector(".card-annotation-board"), "the retained board is withheld after denial");
    assert.ok(!document.querySelector("textarea"), "the retained notes are withheld after denial");
    await click("End exercise and open card");
    assert.equal(document.querySelector("textarea").defaultValue, remote.explanation);
  } finally {
    await act(async () => { root.unmount(); });
    for (const [key, value] of Object.entries(previous)) {
      if (value === undefined) delete globalThis[key]; else globalThis[key] = value;
    }
  }
});

test("authoring denial withholds loaded solutions and recovers exact mutations", async t => {
  const { parseHTML } = await import("linkedom");
  const { act, createElement } = await import("react");
  const { createRoot } = await import("react-dom/client");
  const uiDir = fileURLToPath(new URL(".", import.meta.url));
  const { document, window } = parseHTML("<html><body><main></main></body></html>");
  window.matchMedia = () => ({ matches: true });
  window.confirm = () => true;
  const journal = new Map();
  const scope = command => command.action.kind === "open_authoring" ? "editor-disclosure" : "manage";
  const fakeGlobals = { window, document, HTMLElement: window.HTMLElement, IS_REACT_ACT_ENVIRONMENT: true,
    requestAnimationFrame: callback => setTimeout(callback, 0), cancelAnimationFrame: clearTimeout,
    getComputedStyle: () => ({ getPropertyValue: () => "" }),
    ResizeObserver: class { observe() {} disconnect() {} },
    disclosureTestJournal: {
      save: command => journal.set(scope(command), command),
      acknowledge: command => { if (journal.get(scope(command))?.request === command.request) journal.delete(scope(command)); },
      pending: (_, key) => journal.get(key) ?? null,
    },
  };
  const previous = Object.fromEntries(Object.keys(fakeGlobals).map(key => [key, globalThis[key]]));
  Object.assign(globalThis, fakeGlobals);
  const root = createRoot(document.querySelector("main"));
  const button = name => [...document.querySelectorAll("button")].find(element => element.textContent === name);
  const click = name => act(async () => { button(name).dispatchEvent(new window.Event("click", { bubbles: true })); });
  const route = { fen: "rnbqkbnr/pppppppp/8/8/8/8/PPPPPPPP/RNBQKBNR w KQkq - 0 1", moves: ["e2e4"] };
  const target = { dataset: "test-dataset", card: "disclosure-target", version: "card-version" };
  const card = { card: target.card, version: target.version };
  const activity = { kind: "tactic", attempt: 19 };
  const denied = () => Response.json({ code: "card_answer_hidden", error: "Blind exercise",
    authorization: "authoring-token", activity }, { status: 409 });
  try {
    const { outputFiles: [bundle] } = await build({
      absWorkingDir: uiDir,
      stdin: { contents: `export { MarkedCards, CardAnnotations, useCardFeedback } from "./src/marked_cards.jsx";
        export { DeleteOpeningCard, PersonalTacticEditor } from "./src/card_editors.jsx";`, resolveDir: uiDir },
      bundle: true, platform: "node", format: "cjs", external: ["react", "react-dom"],
      loader: { ".svg": "dataurl" }, write: false,
      plugins: [{
        name: "Authoring disclosure journal fixture",
        setup(plugin) {
          plugin.onResolve({ filter: /^\.\/answer-journal\.js$/ },
            () => ({ path: "journal", namespace: "fixture" }));
          plugin.onLoad({ filter: /^journal$/, namespace: "fixture" }, () => ({
            resolveDir: uiDir,
            contents: `export * from "./src/answer-journal.js";
              export const saveCardAction = async command => globalThis.disclosureTestJournal.save(command);
              export const acknowledgeCardAction = async command => globalThis.disclosureTestJournal.acknowledge(command);
              export const pendingCardAction = async (...args) => globalThis.disclosureTestJournal.pending(...args);`,
          }));
        },
      }],
    });
    const module = { exports: {} };
    new Function("require", "module", "exports", bundle.text)(createRequire(import.meta.url), module, module.exports);

    function Feedback() {
      const annotation = module.exports.useCardFeedback({ dataset: target.dataset, attempt: 19, result: {} }, true);
      return createElement(module.exports.CardAnnotations, { annotation });
    }
    for (const editor of ["MarkedCards", "PersonalTacticEditor", "DeleteOpeningCard", "Feedback"]) {
      await t.test(editor + " clears retained answers on peer Study, hide and missed hints", async sub => {
        const channels = new Set();
        const timers = new Set();
        const timeout = globalThis.setTimeout;
        sub.mock.method(globalThis, "setTimeout", (callback, ms, ...args) => {
          if (ms !== 5000) return timeout(callback, ms, ...args);
          timers.add(callback);
          return callback;
        });
        const cancel = globalThis.clearTimeout;
        sub.mock.method(globalThis, "clearTimeout", id => { if (!timers.delete(id)) cancel(id); });
        const previousChannel = globalThis.BroadcastChannel;
        globalThis.BroadcastChannel = class {
          constructor(name) { if (name === "tempo-opening-disclosure") channels.add(this); }
          close() { channels.delete(this); }
        };
        const hint = () => act(async () => { for (const channel of [...channels]) channel.onmessage?.({ data: null }); });
        const visibility = hidden => act(async () => {
          document.hidden = hidden;
          document.dispatchEvent(new window.Event("visibilitychange"));
        });
        const poll = () => act(async () => {
          for (const tick of [...timers]) { timers.delete(tick); tick(); }
        });
        let blind = false;
        let reads = 0;
        let wait, pendingSignal;
        let active = 0, peak = 0, unavailable = false, conflict = false;
        const feedback = editor === "Feedback";
        const mark = { id: 3, title: "Marked puzzle", current: true };
        const paths = { Feedback: "/api/study/card-notes", MarkedCards: "/api/study/marked/card", PersonalTacticEditor: "/api/tactics/edit",
          DeleteOpeningCard: "/api/openings/removal-preview" };
        const unexpected = [];
        sub.mock.method(globalThis, "fetch", async (path, options) => {
          const url = new URL(path, "http://tempo.test");
          if (url.pathname === "/api/openings/consistency/disclosure") {
            if (feedback) unexpected.push(path);
            return Response.json({ dataset: target.dataset, disclosure_basis: blind ? "issued" : "settled" });
          }
          if (url.pathname === "/api/study/marked") return Response.json([mark]);
          if (url.pathname !== paths[editor] || options.body || url.searchParams.get("dataset") !== target.dataset ||
              (editor === "Feedback" ? url.searchParams.get("attempt") !== "19" :
               editor === "MarkedCards" ? url.searchParams.get("mark") !== String(mark.id) :
                url.searchParams.get("card") !== card.card || url.searchParams.get("version") !== card.version)) {
            unexpected.push(path);
          }
          reads++;
          peak = Math.max(peak, ++active);
          pendingSignal = options.signal;
          const response = unavailable ? Response.json({ code: "view_unavailable" }, { status: 503 })
            : conflict ? denied()
            : blind ? (feedback ? Response.json(null) : denied())
            : Response.json({ target: card, kind: "tactic", title: "Private puzzle", route,
              saved_notes: { revision: 0, notes: { explanation: "Private notes", annotation: "Private annotation", shapes: [] } },
              affected: [{ name: "Private line", route, keep: null }], removed_cards: 1, basis: "opening-basis" });
          const decode = response.json.bind(response);
          response.json = async () => {
            try {
              await wait;
              return await decode();
            } finally {
              active--;
            }
          };
          return response;
        });
        const visible = () => {
          if (editor === "Feedback") assert.match(document.querySelector("main").textContent, /Private notes/);
          else if (editor === "DeleteOpeningCard") assert.ok(button("Confirm delete from repertoire"));
          else assert.ok(document.querySelector(".card-annotation-board") && document.querySelector("textarea"));
        };
        const withheld = () => {
          assert.doesNotMatch(document.querySelector("main").textContent, /Private|e4/);
          assert.ok(!document.querySelector(".card-annotation-board, textarea, input"));
          assert.ok(!button("Confirm delete from repertoire"));
        };
        try {
          await act(async () => { root.render(createElement(editor === "Feedback" ? Feedback : module.exports[editor], { dataset: target.dataset, target })); });
          if (editor === "MarkedCards") await click(mark.title);
          visible();
          if (editor !== "DeleteOpeningCard" && editor !== "Feedback") await click("Next position");
          assert.equal(reads, 1);
          let release;
          wait = new Promise(resolve => { release = resolve; });
          await hint();
          withheld();
          blind = true;
          await hint();
          await hint();
          assert.ok(pendingSignal.aborted);
          assert.equal(reads, 2, "wait for obsolete delivery to finish");
          await act(async () => { release(); });
          withheld();
          assert.equal(reads, 3);
          blind = false;
          await hint();
          visible();
          await visibility(true);
          withheld();
          await hint();
          assert.equal(reads, 4);
          await visibility(false);
          visible();
          blind = true;
          await poll();
          withheld();
          blind = false;
          await poll();
          visible();
          assert.equal(reads, 7);
          await poll();
          assert.equal(reads, feedback ? 8 : 7, "only Study notes refresh without a basis change");
          unavailable = true;
          await hint();
          withheld();
          unavailable = false;
          await poll();
          visible();
          assert.equal(reads, feedback ? 10 : 9, "recover a transient failure on the same basis");
          blind = true;
          await hint();
          withheld();
          const deniedReads = reads;
          conflict = feedback;
          await poll();
          assert.equal(reads, deniedReads + Number(feedback), "terminal denials wait for invalidation");
          if (feedback) {
            withheld();
            conflict = blind = false;
            await poll();
            visible();
            assert.equal(reads, deniedReads + 2, "Study rechecks its own address after a conflict");
          }
          assert.equal(peak, 1);
          assert.deepEqual(unexpected, []);
        } finally {
          await act(async () => { root.render(null); });
          globalThis.BroadcastChannel = previousChannel;
          document.hidden = false;
          assert.equal(channels.size, 0);
          assert.equal(timers.size, 0);
        }
      });
    }

    await t.test("marked removal hides loaded details and recovers without a selected card", async sub => {
      const mark = { id: 3, title: "Supplied tactic", current: true };
      const posts = [];
      let authorized = false;
      sub.mock.method(globalThis, "fetch", async (path, options) => {
        const { pathname } = new URL(path, "http://tempo.test");
        if (pathname === "/api/openings/consistency/disclosure") return Response.json({ dataset: target.dataset, disclosure_basis: "current" });
        if (pathname === "/api/study/marked") return Response.json(authorized ? [] : [mark]);
        if (pathname === "/api/study/marked/card") return Response.json({ target: card, kind: "tactic",
          route, saved_notes: { revision: 0, notes: { explanation: "Private notes", annotation: "", shapes: [] } } });
        assert.equal(pathname, "/api/study/card-action");
        const body = JSON.parse(options.body);
        if (body.action.kind === "open_authoring") {
          assert.deepEqual(body.action, { kind: "open_authoring", target: card, activity, authorization: "authoring-token" });
          authorized = true;
          return Response.json({ kind: "review" });
        }
        assert.deepEqual(body.action, { kind: "remove_tactic", target: card });
        posts.push(body);
        return authorized ? Response.json({ kind: "removed" }) : denied();
      });
      const showMarked = () => act(async () => { root.render(createElement(module.exports.MarkedCards, { dataset: target.dataset })); });
      try {
        await showMarked();
        await click(mark.title);
        assert.ok(document.querySelector(".card-annotation-board"));
        await click("Remove from Study");
        assert.ok(!document.querySelector(".card-annotation-board"));
        assert.ok(!document.querySelector("textarea"));
        assert.ok(button("End exercise and remove card"));
        assert.deepEqual(journal.get("manage"), posts[0]);
        await act(async () => { root.render(null); });
        await showMarked();
        await click("Retry saved card change");
        await click("End exercise and remove card");
        assert.equal(authorized, true);
        assert.deepEqual(posts, Array(3).fill(posts[0]));
        assert.equal(journal.size, 0);
        assert.match(document.querySelector("main").textContent, /No marked cards/);
      } finally {
        await act(async () => { root.render(null); });
        journal.clear();
      }
    });

    await t.test("replacement hides its loaded board and PGN across authorization", async sub => {
      let authorized = false;
      let saved = false;
      const posts = [];
      sub.mock.method(globalThis, "fetch", async (path, options) => {
        const { pathname } = new URL(path, "http://tempo.test");
        if (pathname === "/api/openings/consistency/disclosure") return Response.json({ dataset: target.dataset, disclosure_basis: "current" });
        if (pathname === "/api/tactics/edit") return Response.json({ title: "Personal tactic", route });
        const body = JSON.parse(options.body);
        if (pathname === "/api/study/card-action") {
          assert.deepEqual(body.action, { kind: "open_authoring", target: card, activity, authorization: "authoring-token" });
          authorized = true;
          return Response.json({ kind: "review" });
        }
        assert.equal(pathname, "/api/tactics/replace");
        posts.push(body);
        return authorized ? Response.json({ kind: "replaced", target: { card: "new-puzzle", version: "new-version" } }) : denied();
      });
      try {
        await act(async () => {
          root.render(createElement(module.exports.PersonalTacticEditor, { target, onSaved: () => { saved = true; } }));
        });
        assert.ok(document.querySelector("textarea"));
        await act(async () => { document.querySelector("form").dispatchEvent(new window.Event("submit", { bubbles: true, cancelable: true })); });
        assert.ok(!document.querySelector("textarea"));
        assert.ok(!document.querySelector(".card-annotation-board"));
        await click("End exercise and open editor");
        assert.ok(!document.querySelector("textarea"));
        await click("Retry saved change");
        assert.equal(saved, true);
        assert.match(posts[0].pgn, /e4/);
        assert.deepEqual(posts, [posts[0], posts[0]]);
        assert.equal(journal.size, 0);
      } finally {
        await act(async () => { root.render(null); });
        journal.clear();
      }
    });

    await t.test("opening removal withholds a retained preview after a denied refresh", async sub => {
      let reads = 0;
      sub.mock.method(globalThis, "fetch", async path => {
        if (path === "/api/openings/consistency/disclosure") return Response.json({ dataset: target.dataset, disclosure_basis: "current" });
        assert.equal(new URL(path, "http://tempo.test").pathname, "/api/openings/removal-preview");
        return ++reads === 1 ? Response.json({ affected: [{ name: "Private line", route, keep: null }],
          removed_cards: 1, basis: "opening-basis" }) : denied();
      });
      const showPreview = () => act(async () => {
        root.render(createElement(module.exports.DeleteOpeningCard, { target: { ...target } }));
      });
      try {
        await showPreview();
        assert.match(document.querySelector("main").textContent, /Private line/);
        await showPreview();
        assert.ok(button("End exercise and open preview"));
        assert.ok(!button("Confirm delete from repertoire"));
        assert.doesNotMatch(document.querySelector("main").textContent, /Private line/);
      } finally {
        await act(async () => { root.render(null); });
      }
    });
  } finally {
    await act(async () => { root.unmount(); });
    for (const [key, value] of Object.entries(previous)) {
      if (value === undefined) delete globalThis[key]; else globalThis[key] = value;
    }
  }
});
