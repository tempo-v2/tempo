import assert from "node:assert/strict";
import { createRequire } from "node:module";
import { test } from "node:test";
import { fileURLToPath } from "node:url";
import { Chess } from "chess.js";
import { build } from "esbuild";
import { parseHTML } from "linkedom";
import { act, createElement } from "react";
import { createRoot } from "react-dom/client";
import { installBoardGeometry } from "./board-fixture.js";

test("Study opens the issued reply, compares a saved d5, and recovers an edit without losing the original draft", async t => {
  const dir = fileURLToPath(new URL(".", import.meta.url));
  const { outputFiles: [bundle] } = await build({
    absWorkingDir: dir, stdin: { resolveDir: dir,
      contents: 'export * from "./src/edit_opening.jsx"; export { CardAnalysis } from "./src/card_analysis.jsx";' },
    bundle: true, platform: "node",
    format: "cjs", external: ["react", "react-dom"], write: false,
  });
  const { document, window } = parseHTML("<html><body><main></main></body></html>");
  const restoreGeometry = installBoardGeometry(window);
  const journal = new Map();
  const saved = [];
  const authoringHandoffs = [];
  const calls = [];
  let protectedCard = null;
  let proofUnavailable = false;
  let heldProof;
  let poll;
  const schedule = globalThis.setTimeout;
  t.mock.method(globalThis, "setTimeout", (callback, delay, ...args) => {
    const timer = schedule(callback, delay, ...args);
    if (delay === 5000 && callback.name === "poll") poll = () => { clearTimeout(timer); return callback(); };
    return timer;
  });
  const channels = new Set();
  const originalChannel = globalThis.BroadcastChannel;
  t.after(() => { globalThis.BroadcastChannel = originalChannel; });
  globalThis.BroadcastChannel = class {
    constructor(name) { if (name === "tempo-opening-disclosure") channels.add(this); }
    close() { channels.delete(this); }
    postMessage() {}
  };
  const announce = () => act(async () => {
    for (const channel of [...channels]) channel.onmessage();
  });
  let withholdPreview = true;
  let holdStockfish = false;
  const heldStockfish = [];
  const globals = {
    window, document, IS_REACT_ACT_ENVIRONMENT: true, HTMLElement: window.HTMLElement, Event: window.Event,
    ResizeObserver: class { observe() {} disconnect() {} },
    requestAnimationFrame: handler => setTimeout(handler, 0), cancelAnimationFrame: clearTimeout,
    getComputedStyle: () => ({ display: "block" }),
    navigator: { locks: { request: (_name, work) => Promise.resolve().then(work) } },
    localStorage: { getItem: key => journal.get(key) ?? null,
      setItem: (key, value) => journal.set(key, value), removeItem: key => journal.delete(key) },
  };
  const previous = Object.fromEntries(Object.keys(globals).map(key => [key, Object.getOwnPropertyDescriptor(globalThis, key)]));
  for (const [key, value] of Object.entries(globals)) {
    Object.defineProperty(globalThis, key, { value, configurable: true, writable: true });
  }
  window.matchMedia = () => ({ matches: true, addEventListener() {}, removeEventListener() {} });
  const module = { exports: {} };
  new Function("require", "module", "exports", bundle.text)(createRequire(import.meta.url), module, module.exports);
  const { StudyOpeningEditor } = module.exports;
  const root = createRoot(document.querySelector("main"));

  const first = new Chess();
  first.loadPgn("1. e4 e5 2. Nf3 Nc6 3. Bc4 Bc5 4. c3 Nf6 5. d4 exd4 6. cxd4 Bb4+ 7. Nc3 Nxe4 8. O-O Bxc3 9. bxc3 d5 10. Bd3 O-O");
  const second = new Chess();
  second.loadPgn("1. e4 e5 2. Nf3 Nc6 3. Bc4 Bc5 4. c3 Nf6 5. d4 exd4 6. cxd4 Bb4+ 7. Nc3 Nxe4 8. Kf1 d5");
  const [firstMoves, secondMoves] = [first, second].map(game => game.history({ verbose: true }));
  const firstFen = firstMoves[15].before;
  const secondFen = secondMoves[15].before;
  const extendedBoard = new Chess(firstFen);
  extendedBoard.move("d5");
  const extensionFen = extendedBoard.fen();
  const extension = [extendedBoard.moves({ verbose: true })[0]];
  extendedBoard.move(extension[0].lan);
  extension.push(extendedBoard.moves({ verbose: true })[0]);
  const extensionMoves = extension.map(move => move.lan);
  const extensionPgn = `9. ${extension[0].san} ${extension[1].san}`;
  const dataset = "profile";
  const book = "black-italian";
  const current = { card: "a".repeat(64), version: "opening:1:current" };
  const similar = { card: "b".repeat(64), version: "opening:1:similar" };
  const line = (id, name, moves) => ({
    kind: "editable", dataset, id, name, ply: 15, start_at: 0, repertoire_id: book, color: "black", revision: 3,
    route: { fen: firstMoves[0].before, moves: moves.map(move => move.lan) },
  });
  const left = line("left", "Castled", firstMoves);
  const right = line("right", "King moved", secondMoves);
  const heldOpenings = new Map();
  function holdOpening(card) {
    let reply;
    heldOpenings.set(card, new Promise(resolve => { reply = resolve; }));
    return reply;
  }
  t.mock.method(globalThis, "fetch", async (path, request) => {
    const address = new URL(path, "https://tempo.test");
    const input = request?.body && JSON.parse(request.body);
    calls.push({ path: address.pathname, input, query: Object.fromEntries(address.searchParams) });
    switch (address.pathname) {
      case "/api/study/card-analysis":
        return Response.json({ dataset, boards: [{ ...left,
          editor: { ...current, kind: "opening", editable: true, title: left.name } }] });
      case "/api/openings/consistency/disclosure":
        if (heldProof) return heldProof;
        if (proofUnavailable) return Response.json({}, { status: 503 });
        return Response.json({ dataset, disclosure_basis: protectedCard ?? "open" });
      case "/api/openings/edit":
        if (input) {
          saved.push(input);
          if (saved.length === 1) throw new Error("Reply lost");
          return Response.json({ id: "edited-right", revision: 4, requeued: 0, repertoire: { id: book, color: "black" } });
        }
        {
          const card = address.searchParams.get("card");
          if (card === protectedCard) return Response.json({ code: "card_answer_hidden", error: "Hidden reply" }, { status: 409 });
          const held = heldOpenings.get(card);
          heldOpenings.delete(card);
          return held ?? Response.json(card === current.card ? left : right);
        }
      case "/api/openings/pgn":
        assert.equal(input.variations, true);
        if (input.pgn === extensionPgn) return Response.json({ main: { fen: extensionFen, moves: extensionMoves }, variations: [] });
        return Response.json({ main: { fen: firstFen, moves: ["b4c3"] }, variations: [{ fen: firstFen, moves: ["d7d5"] }] });
      case "/api/openings/engine-moves":
        if (holdStockfish) await new Promise(resolve => heldStockfish.push(resolve));
        return new Response(JSON.stringify({ status: "evaluated", depth: 20, lines: [
          { first_move: "b4c3", score: { kind: "centipawns", white: 20 } },
          { first_move: "d7d5", score: { kind: "centipawns", white: 64 } },
        ] }) + "\n",
          { headers: { "Content-Type": "application/x-ndjson" } });
      case "/api/openings/maia":
        return Response.json({ kind: "unavailable" });
      case "/api/openings/repertoires":
        return Response.json([{ id: book, color: "black", example_line: "Black Italian" }]);
      case "/api/openings/similar-moves":
        if (protectedCard === similar.card) return Response.json({ status: "withheld" });
        return Response.json({ status: "ranked", moves: [], current, coverage: { first_move: "b4c3" },
          nearby: input.nearby ? [{
            target: similar, first_move: "d7d5", san: "d5", distance: 6,
            example: { fen: secondFen, position_id: "king-moved" },
          }] : undefined });
      case "/api/openings/consistency/compare":
        assert.deepEqual(input, { dataset, targets: [current, similar] });
        if (input && calls.filter(call => call.path === address.pathname).length === 1) {
          const saved = { variation: "Private variation" };
          return Response.json({ status: "compared", boards: [{ saved, alternative: saved }] });
        }
        return Response.json({ status: "busy" });
      case "/api/analysis/threat":
        return Response.json({ status: "unavailable" });
      case "/api/openings/edit/preview":
        assert.equal(input.line_id, right.id);
        if (withholdPreview) return Response.json({ kind: "blind" });
        return Response.json({ kind: "ready", basis: "a".repeat(64), affected: [{ name: right.name, route: right.route, keep: 15 }] });
      default:
        throw new Error("Unexpected call " + path);
    }
  });
  const button = (label, region = document) => [...region.querySelectorAll("button")].find(node => (node.textContent.trim() === label || node.dataset.san === label));
  const settle = () => act(() => new Promise(resolve => setTimeout(resolve, 140)));
  const setHidden = value => act(async () => {
    document.hidden = value;
    document.dispatchEvent(new window.Event("visibilitychange"));
  });
  const notation = (region = document) => {
    const input = region.querySelector("textarea");
    return input.value || input.defaultValue;
  };
  const lookups = card => calls.filter(call => call.path === "/api/openings/edit" && call.query.card === card)
    .map(call => call.query);
  const threatCalls = () => calls.filter(call => call.path === "/api/analysis/threat").map(call => call.input);
  const click = label => act(async () => {
    const control = [...document.querySelectorAll("button")].find(node => (node.textContent.trim() === label || node.dataset.san === label) && !node.disabled);
    assert.ok(control && !control.disabled, label);
    control.click();
  });
  function key(target, name) {
    const event = new window.Event("keydown", { bubbles: true, cancelable: true });
    Object.assign(event, { key: name, shiftKey: false });
    target.dispatchEvent(event);
  }

  try {
    const source = { fen: secondFen, moves: ["b4c3"], variations: [["d7d5"]],
      dataset, repertoire: book, color: "black" };
    const handlers = { sounds: { cancel() {}, play() {} }, onCancel() {},
      onAuthor: route => authoringHandoffs.push(route), analysisDraft: source };
    await t.test("CardAnalysis coalesces peer hints while an obsolete proof fetch drains", async () => {
      const proofs = () => calls.filter(call => call.path === "/api/openings/consistency/disclosure").length;
      await act(async () => root.render(createElement(module.exports.CardAnalysis, {
        opened: { ref: { dataset, kind: "opening", id: 17, revision: 1 } },
        sounds: handlers.sounds, close() {},
      })));
      assert.equal(proofs(), 1);
      let finish;
      heldProof = new Promise(resolve => { finish = resolve; });
      await announce();
      assert.equal(proofs(), 2);
      await announce();
      const inFlightCount = proofs();
      heldProof = null;
      await act(async () => finish(Response.json({ dataset, disclosure_basis: "obsolete" })));
      assert.equal(inFlightCount, 2);
      assert.equal(proofs(), 3);
    });
    await act(async () => root.render(null));
    calls.length = 0;
    for (const entry of ["analysis", "analysis then Edit", "ordinary editor"]) {
      await t.test(entry + " preserves comparison editor permissions", async () => {
        let target = { dataset, ...current };
        if (entry !== "ordinary editor") {
          await act(async () => root.render(createElement(module.exports.CardAnalysis, {
            opened: { ref: { dataset, kind: "opening", id: 17, revision: 1 } },
            sounds: handlers.sounds, close() {}, onEditCard(value) { target = value; },
          })));
          await settle();
          if (entry === "analysis then Edit") await click("Edit");
        }
        if (entry !== "analysis") {
          await act(async () => root.render(createElement(StudyOpeningEditor, {
            target, sounds: handlers.sounds, onCancel() {}, onSaved() {},
          })));
          await settle();
        }
        await click("Similar positions");
        await settle();
        await click("d5 · Distance 6");
        const deny = holdOpening(similar.card);
        await click("Edit similar reply");
        await act(async () => deny(Response.json({
          code: "card_answer_hidden", error: "Hidden reply", authorization: "token",
          activity: { kind: "opening", run: 1, revision: 0 },
        }, { status: 409 })));
        assert.match(document.body.textContent, /Hidden reply/);
        assert.equal(Boolean(button("End exercise and open editor")), entry === "ordinary editor");
        if (entry !== "ordinary editor") {
          await click("Retry");
          await settle();
          assert.ok(button("Save and return to comparison"));
        }
        assert.ok(!calls.some(call => call.path === "/api/study/card-action"));
      });
      await act(async () => root.render(null));
      calls.length = 0;
    }
    await act(async () => root.render(module.exports.renderComparisonEditor({ dataset, ...similar }, handlers)));
    await settle();
    assert.ok(button("Add imported branches to repertoire") && !button("Add imported branches to repertoire").disabled, document.body.textContent);
    await click("Add imported branches to repertoire");
    assert.deepEqual(authoringHandoffs.at(-1), {
      fen: right.route.fen, moves: [...right.route.moves.slice(0, 15), "b4c3"],
      variations: [[...right.route.moves.slice(0, 15), "d7d5"]], start_at: 15, dataset, color: "black",
      savedRef: { kind: "edit", dataset, ...similar, id: right.id, revision: right.revision },
      destination: { id: book, color: "black", example_line: right.name },
    });
    await act(async () => root.render(null));
    await act(async () => root.render(module.exports.renderComparisonEditor({ dataset, ...similar }, {
      ...handlers, analysisDraft: { ...source, dataset: "other-profile" },
    })));
    await settle();
    assert.equal(button("Add imported branches to repertoire"), undefined);
    assert.match(document.body.textContent, /comparison position no longer matches/);
    assert.equal(saved.length, 0, "seeding an addressed editor never mutates the repertoire");
    await act(async () => root.render(null));
    calls.length = 0;
    authoringHandoffs.length = 0;


    await act(async () => root.render(createElement(StudyOpeningEditor, {
      target: { dataset, ...current }, sounds: { cancel() {}, play() {} },
      onCancel: () => {}, onPendingSave: () => {}, onAuthor: route => authoringHandoffs.push(route),
      onSaved: () => assert.fail("Saving the other line must not complete the original Study edit"),
    })));
    await settle();
    assert.equal(calls.find(call => call.path === "/api/openings/engine-moves").input.fen, firstFen);
    const history = document.querySelector('[aria-label="Line moves"]');
    assert.equal(history.querySelector('[aria-current="step"]').textContent, "8. O-O");
    await act(async () => key(history, "x"));
    await settle();
    assert.deepEqual(threatCalls(), [{ fen: firstFen }]);

    holdStockfish = true;
    await act(async () => key(history, "ArrowLeft"));
    assert.equal(history.querySelector('[aria-current="step"]').textContent, "7… Nxe4");
    await settle();
    assert.equal(heldStockfish.length, 1, "ordinary Stockfish started for the earlier position");
    assert.deepEqual(threatCalls(), [{ fen: firstFen }, { fen: firstMoves[14].before }],
      "the earlier position's explicit threat is independent of ordinary Stockfish");
    await act(async () => key(history, "ArrowRight"));
    assert.equal(history.querySelector('[aria-current="step"]').textContent, "8. O-O");
    await act(async () => heldStockfish.shift()());
    await settle();
    assert.equal(heldStockfish.length, 1, "ordinary Stockfish started for the revisited position");
    assert.deepEqual(calls.filter(call => call.path === "/api/openings/engine-moves").slice(-2).map(call => call.input), [
      { fen: firstMoves[14].before, move_analysis: true }, { fen: firstFen, move_analysis: true },
    ]);
    assert.deepEqual(threatCalls(), [{ fen: firstFen }, { fen: firstMoves[14].before }, { fen: firstFen }],
      "revisiting the same FEN requests its threat even while fresh Stockfish delivery is pending");
    holdStockfish = false;
    await act(async () => heldStockfish.shift()());
    await settle();
    assert.deepEqual(threatCalls(), [{ fen: firstFen }, { fen: firstMoves[14].before }, { fen: firstFen }],
      "ordinary engine completion does not restart threat");
    await act(async () => key(history, "x"));
    await settle();

    await act(async () => document.querySelector(".analysis-pgn a").click());
    await setHidden(true);
    assert.equal(document.querySelector(".analysis-pgn textarea"), null);
    const reauthorization = holdOpening(current.card);
    await setHidden(false);
    assert.equal(document.querySelector(".analysis-pgn textarea"), null, "the paste field needs current disclosure");
    await act(async () => reauthorization(Response.json(left)));
    await settle();
    assert.ok(document.querySelector(".analysis-pgn textarea"), "the Lichess paste box returns after matching reauthorization");
    await act(async () => {
      const textarea = document.querySelector(".analysis-pgn textarea");
      textarea.value = "8... Bxc3 (8... d5)";
      textarea.dispatchEvent(new window.Event("input", { bubbles: true }));
    });
    await setHidden(true);
    await setHidden(false);
    await settle();
    assert.equal(document.querySelector(".analysis-pgn textarea").value, "8... Bxc3 (8... d5)");
    await click("Import PGN branches");
    await click("View imported branch 2");
    assert.match(document.body.textContent, /2 imported branches/);
    await act(async () => document.querySelector(".analysis-pgn a").click());
    await act(async () => {
      const textarea = document.querySelector(".analysis-pgn textarea");
      textarea.value = extensionPgn;
      textarea.dispatchEvent(new window.Event("input", { bubbles: true }));
    });
    await click("Import PGN branches");
    assert.match(document.body.textContent, /2 imported branches/, "the second import retains the earlier alternative");
    await click("Add imported branches to repertoire");
    assert.deepEqual(authoringHandoffs, [{ fen: left.route.fen, moves: [...left.route.moves.slice(0, 15), "d7d5", ...extensionMoves],
      variations: [[...left.route.moves.slice(0, 15), "b4c3"]], start_at: 15, dataset, color: "black",
      savedRef: { kind: "edit", dataset, ...current, id: left.id, revision: left.revision },
      destination: { id: book, color: "black", example_line: left.name } }]);
    assert.equal(saved.length, 0, "branch handoff is not a Study edit command");
    await click("Discard imported branches and return to line");
    await settle();
    await click("d5");
    assert.equal(saved.length, 0);
    assert.equal(button("Preview reply replacement"), undefined, "an exploratory move has not staged a save");
    assert.equal(button("Use d5 in this edit").closest(".opening-stage-actions").parentElement.getAttribute("aria-label"), "Line details", "staging is in the visible details pane, not below the timeline");
    await click("Use d5 in this edit");
    const originalDraft = document.querySelector("textarea").value;
    assert.match(originalDraft, /O-O d5$/);
    await t.test("another window can revoke and restore the visible editor without losing the draft", async () => {
      protectedCard = current.card;
      await announce();
      assert.equal(Boolean(document.querySelector("textarea")), false, "the parent saved route must disappear");
      protectedCard = null;
      await announce();
      assert.equal(notation(), originalDraft);
    });
    protectedCard = null;
    await t.test("failed disclosure observations refresh addressed data without restarting Stockfish", async () => {
      await settle();
      const count = () => calls.filter(call => call.path.endsWith("/engine-moves")).length;
      const before = count();
      const reads = lookups(current.card).length;
      proofUnavailable = true;
      for (let index = 0; index < 2; index++) {
        await act(async () => poll?.());
        await settle();
        assert.equal(notation(), originalDraft);
      }
      proofUnavailable = false;
      assert.equal(lookups(current.card).length, reads + 2);
      assert.equal(count(), before);
    });
    const initialLookups = lookups(current.card).length;
    const protectedReply = holdOpening(current.card);
    const callsBeforeHide = calls.length;
    await setHidden(true);
    assert.equal(document.querySelector("textarea"), null, "hide removes the Study saved route from the DOM");
    await setHidden(false);
    assert.equal(document.querySelector("textarea"), null, "wait for a current authorization read");
    assert.equal(lookups(current.card).length, initialLookups + 1);
    assert.deepEqual(calls.slice(callsBeforeHide).map(call => call.path).filter(path => path !== "/api/openings/consistency/disclosure"), ["/api/openings/edit"],
      "no optional sources run before the saved route is authorized");
    assert.deepEqual(lookups(current.card).at(-1), { dataset, ...current });
    await act(async () => protectedReply(Response.json(
      { code: "card_answer_hidden", error: "The exercise is hiding this reply." }, { status: 409 },
    )));
    assert.match(document.body.textContent, /exercise is hiding this reply/);
    assert.equal(document.querySelector("textarea"), null, "a protected reply does not reuse the old route");
    assert.equal(document.querySelector('[aria-label="Line moves"]'), null);
    assert.doesNotMatch(document.body.textContent, /Castled/);

    const failedReply = holdOpening(current.card);
    await click("Retry");
    await act(async () => failedReply(Response.json(
      { error: "This opening read failed." }, { status: 500 },
    )));
    assert.match(document.body.textContent, /opening read failed/);
    assert.equal(document.querySelector("textarea"), null, "a failed reauthorization cannot disclose the old route");
    await click("Retry");
    assert.equal(notation(), originalDraft, "the authorized Study draft survives");
    await settle();
    const priorThreats = threatCalls();
    await act(async () => key(document.querySelector('[aria-label="Line moves"]'), "ArrowLeft"));
    await click("Similar positions");
    await settle();
    await click("d5 · Distance 6");
    assert.match(document.querySelector('[aria-label="Compare positions"]').textContent, /Current position.*Bxc3.*Similar saved position.*d5/s);
    const compared = document.querySelector('[aria-label="Compare positions"]');
    const [originalBoard, similarBoard] = compared.querySelectorAll(".board-display");
    const [originalToggle, similarToggle] = compared.querySelectorAll("[data-threat-toggle]");
    assert.deepEqual(threatCalls(), priorThreats);
    await act(async () => key(similarBoard, "x"));
    await settle();
    assert.equal(originalToggle.getAttribute("aria-pressed"), "false");
    assert.equal(similarToggle.getAttribute("aria-pressed"), "true");
    await act(async () => key(originalBoard, "x"));
    await settle();
    assert.deepEqual(threatCalls(), [
      ...priorThreats, { fen: similarBoard.dataset.fen }, { fen: originalBoard.dataset.fen },
    ]);
    await click("Check both with Stockfish");
    await settle();
    assert.match(compared.textContent, /Private variation/);
    await t.test("a missed hint retires selected replies and engine results without repeating the comparison", async () => {
      await click("Analyze position");
      await act(async () => compared.querySelector(".analysis-pgn a").click());
      await act(async () => {
        const field = compared.querySelector(".analysis-pgn textarea");
        field.value = "8... Bxc3";
        field.dispatchEvent(new window.Event("input", { bubbles: true }));
      });
      await settle();
      const engineCount = () => calls.filter(call => call.path.endsWith("/engine-moves")).length;
      const before = engineCount();
      protectedCard = similar.card;
      await act(async () => poll?.());
      await settle();
      assert.equal(Boolean(button("d5 · Distance 6")), false);
      assert.doesNotMatch(document.body.textContent, /Private variation/);
      assert.equal(compared.querySelector("textarea"), null);
      assert.equal(notation(), originalDraft);
      protectedCard = null;
      await announce();
      await settle();
      assert.ok(button("Edit similar reply"));
      assert.equal(compared.querySelector(".analysis-pgn textarea").value, "8... Bxc3");
      assert.doesNotMatch(document.body.textContent, /Private variation/);
      assert.equal(engineCount(), before);
      assert.equal(calls.filter(call => call.path.endsWith("/compare")).length, 1);
    });
    protectedCard = null;
    await click("Check both with Stockfish");
    await settle();
    assert.match(document.querySelector('[aria-label="Compare positions"]').textContent, /could not compare/);
    await click("Edit similar reply");
    await settle();
    await click("Bxc3");
    await click("Use Bxc3 in this edit");
    await click("Preview reply replacement");
    assert.match(document.body.textContent, /Finish the current Study exercise, then retry the preview/);
    assert.equal(document.querySelector('[aria-label="Replacement preview"]'), null);
    assert.equal(saved.length, 0);
    withholdPreview = false;
    await click("Preview reply replacement");
    assert.equal(saved.length, 0, "preview is read-only");
    assert.match(document.querySelector('[aria-label="Replacement preview"]').textContent, /King moved/);
    await click("Save and return to comparison");
    assert.match(document.body.textContent, /Reply lost/);
    const nested = () => document.querySelector('section[aria-label="Similar positions"]');
    const comparisonDraft = notation(nested());
    const pendingEntry = journal.get("tempo-line-edit:" + dataset);
    assert.ok(pendingEntry);
    await t.test("nested disclosure rechecks preserve an unresolved save and never redeliver it", async () => {
      protectedCard = similar.card;
      await announce();
      assert.equal(Boolean(nested().querySelector("textarea")), false);
      assert.equal(notation(), originalDraft);
      protectedCard = null;
      await announce();
      assert.equal(notation(nested()), comparisonDraft);
      assert.equal(saved.length, 1);
      assert.equal(journal.get("tempo-line-edit:" + dataset), pendingEntry);
    });
    protectedCard = null;
    const heldComparison = holdOpening(similar.card);
    await setHidden(true);
    assert.equal(document.querySelector("textarea"), null, "hide removes both editors' saved routes");
    await setHidden(false);
    assert.deepEqual(lookups(similar.card).at(-1), { dataset, ...similar });
    assert.equal(nested().querySelector("textarea"), null, "the nested editor also waits for authorization");
    assert.equal(journal.get("tempo-line-edit:" + dataset), pendingEntry, "hide leaves the durable edit journal alone");
    await act(async () => heldComparison(Response.json(right)));
    assert.equal(notation(nested()), comparisonDraft);
    await click("Retry save");
    assert.equal(saved.length, 2);
    assert.deepEqual(saved[0], saved[1]);
    assert.equal(saved[0].line_id, right.id);
    assert.equal(saved[0].preview, "a".repeat(64));
    assert.equal(notation(), originalDraft);
    assert.match(document.body.textContent, /This saved line changed/);
    assert.equal(button("Preview reply replacement").disabled, true);
    assert.ok(calls.every(call => !call.path.startsWith("/api/study/")), "analysis and authoring use no Study commands");
  } finally {
    restoreGeometry();
    await act(async () => {
      root.unmount();
      for (const release of heldStockfish) release();
    });
    for (const [key, descriptor] of Object.entries(previous)) {
      if (descriptor) Object.defineProperty(globalThis, key, descriptor);
      else delete globalThis[key];
    }
  }
});

test("Workspace PGN preview fences old positions, destination changes and reopened handoffs while preserving current branch selection", async t => {
  const dir = fileURLToPath(new URL(".", import.meta.url));
  const { outputFiles: [bundle] } = await build({
    absWorkingDir: dir, entryPoints: ["src/opening_workspace.jsx"], bundle: true, platform: "node",
    format: "cjs", external: ["react", "react-dom"], write: false,
  });
  const module = { exports: {} };
  new Function("require", "module", "exports", bundle.text)(createRequire(import.meta.url), module, module.exports);
  const { WorkspacePgnImport } = module.exports;
  const { document, window } = parseHTML("<html><body><main></main></body></html>");
  const globals = { window, document, HTMLElement: window.HTMLElement, Event: window.Event, IS_REACT_ACT_ENVIRONMENT: true };
  const previous = Object.fromEntries(Object.keys(globals).map(key => [key, Object.getOwnPropertyDescriptor(globalThis, key)]));
  Object.assign(globalThis, globals);
  let hidden = false;
  Object.defineProperty(document, "hidden", { configurable: true, get: () => hidden });
  const root = createRoot(document.querySelector("main"));
  const fen = new Chess().fen();
  const original = { fen: "", moves: ["e2e4"] };
  const changed = { fen: "", moves: ["d2d4"] };
  const main = { fen, moves: ["e2e4", "e7e5"] };
  const alternative = { fen, moves: ["e2e4", "c7c5"] };
  const parsed = { main, variations: [alternative] };
  const deliveries = [];
  const imports = [];
  const selections = [];
  t.mock.method(globalThis, "fetch", (path, request) => {
    assert.equal(path, "/api/openings/pgn");
    const delivery = Promise.withResolvers();
    deliveries.push({ ...delivery, signal: request.signal, input: JSON.parse(request.body) });
    return delivery.promise;
  });
  const mount = (route, scope, tag) => act(async () => root.render(createElement(WorkspacePgnImport, {
    route, scope, color: "white", onImport: (...args) => imports.push([tag, ...args]),
    onChoose: (...args) => selections.push([tag, ...args]),
  })));
  const click = label => act(async () => {
    const button = [...document.querySelectorAll("button, a")].find(item => item.textContent.trim() === label);
    assert.ok(button, label);
    button.click();
  });
  const paste = () => act(async () => {
    const field = document.querySelector("textarea");
    field.value = "1. e4 e5 (1... c5)";
    field.dispatchEvent(new window.Event("input", { bubbles: true }));
  });
  const settle = index => act(async () => deliveries[index].resolve(Response.json(parsed)));
  const visible = () => [...document.querySelectorAll("button")].some(item => item.textContent.includes("View imported branch"));
  try {
    await mount(original, ["dataset", "a"], "old");
    await click("Paste PGN"); await paste(); await click("Import PGN branches");
    assert.deepEqual(deliveries[0].input, { pgn: "1. e4 e5 (1... c5)", variations: true });
    await mount(changed, ["dataset", "a"], "newer");
    assert.equal(deliveries[0].signal.aborted, true);
    await settle(0);
    assert.equal(imports.length, 0);
    assert.equal(visible(), false);

    await mount(original, ["dataset", "a"], "revisited");
    await paste(); await click("Import PGN branches");
    await mount(original, ["dataset", "b"], "changed destination");
    assert.equal(deliveries[1].signal.aborted, true);
    await settle(1);
    assert.equal(imports.length, 0);
    assert.equal(document.querySelector(".analysis-pgn textarea"), null, "a changed destination never inherits the old paste");
    await click("Paste PGN");

    await paste(); await click("Import PGN branches");
    await click("Analyze on Lichess");
    assert.equal(deliveries[2].signal.aborted, true);
    await settle(2);
    assert.equal(imports.length, 0);
    await click("Import PGN branches");
    hidden = true;
    await act(async () => document.dispatchEvent(new window.Event("visibilitychange")));
    assert.equal(deliveries[3].signal.aborted, true);
    await settle(3);
    hidden = false;
    await act(async () => document.dispatchEvent(new window.Event("visibilitychange")));
    await click("Import PGN branches");
    await mount(original, ["dataset", "b"], "current callback");
    await settle(4);
    assert.deepEqual(imports, [["current callback", main.moves, [alternative.moves]]]);
    await mount({ ...main, fen: "" }, ["dataset", "b"], "after import");
    assert.equal(visible(), true, "the accepted import retains sibling branch controls");
    await click("View imported branch 2");
    assert.deepEqual(selections, [["after import", alternative.moves, [main.moves]]]);
    await mount({ ...alternative, fen: "" }, ["dataset", "b"], "after choice");
    assert.equal(visible(), true);
    await mount({ fen: "", moves: [...alternative.moves, "g1f3"] }, ["dataset", "b"], "new edit");
    assert.equal(visible(), false, "manual edits retire stale imported branch controls");
  } finally {
    await act(async () => root.unmount());
    for (const [key, descriptor] of Object.entries(previous)) {
      if (descriptor) Object.defineProperty(globalThis, key, descriptor);
      else delete globalThis[key];
    }
  }
});

test("long Lichess export opens the current setup position and retains the complete download and import anchor", async t => {
  const dir = fileURLToPath(new URL(".", import.meta.url));
  const { outputFiles: [bundle] } = await build({
    absWorkingDir: dir, stdin: { resolveDir: dir, contents: `
      export { LichessAnalysis } from "./src/lichess_analysis.jsx";
      export { analysisPgnRoutes } from "./src/analysis_pgn.js";
    ` }, bundle: true, platform: "node", format: "cjs", external: ["react", "react-dom"], write: false,
  });
  const module = { exports: {} };
  new Function("require", "module", "exports", bundle.text)(createRequire(import.meta.url), module, module.exports);
  const { LichessAnalysis, analysisPgnRoutes } = module.exports;
  const { document, window } = parseHTML("<html><body><main></main></body></html>");
  const previous = Object.fromEntries(["document", "window", "IS_REACT_ACT_ENVIRONMENT"].map(key => [key, Object.getOwnPropertyDescriptor(globalThis, key)]));
  Object.assign(globalThis, { document, window, IS_REACT_ACT_ENVIRONMENT: true });
  const root = createRoot(document.querySelector("main"));
  try {
    const game = new Chess();
    game.move("e4");
    game.move("e5");
    const fen = game.fen();
    const moves = [...Array.from({ length: 240 }, () => ["g1f3", "g8f6", "f3g1", "f6g8"]).flat(), "g1f3"];
    const displayed = new Chess(fen);
    for (const move of moves) displayed.move(move);
    let opened = false;
    await act(async () => root.render(createElement(LichessAnalysis, {
      route: { fen, moves }, color: "black", opening: true, fromCurrentPosition: true, onOpen: () => { opened = true; },
    })));
    const [link, download] = document.querySelectorAll("a");
    assert.equal(link.textContent, "Analyze current position on Lichess");
    assert.equal(decodeURIComponent(new URL(link.getAttribute("href")).pathname.split("/standard/")[1]), displayed.fen());
    assert.equal(new URL(link.getAttribute("href")).searchParams.get("color"), "black");
    assert.notEqual(displayed.fen(), fen);
    assert.equal(download.getAttribute("download"), "tempo-opening.pgn");
    const replay = new Chess();
    replay.loadPgn(decodeURIComponent(download.getAttribute("href").split(",")[1]));
    assert.equal(replay.fen(), displayed.fen());
    assert.deepEqual(replay.history({ verbose: true }).map(move => move.lan), moves);
    await act(async () => link.click());
    assert.ok(opened);
    assert.deepEqual(analysisPgnRoutes({ main: { fen: displayed.fen(), moves: ["b8c6"] },
      variations: [{ fen: displayed.fen(), moves: ["g8f6"] }] }, { fen, moves }),
      [[...moves, "b8c6"], [...moves, "g8f6"]]);
  } finally {
    await act(async () => root.unmount());
    for (const [key, descriptor] of Object.entries(previous)) {
      if (descriptor) Object.defineProperty(globalThis, key, descriptor);
      else delete globalThis[key];
    }
  }
});
