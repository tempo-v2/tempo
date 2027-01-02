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

async function mount(t, entry, transform = text => text) {
  const { outputFiles: [bundle] } = await build({ absWorkingDir: fileURLToPath(new URL(".", import.meta.url)),
    stdin: { resolveDir: fileURLToPath(new URL(".", import.meta.url)), contents: entry }, bundle: true,
    platform: "node", format: "cjs", external: ["react", "react-dom"], write: false });
  const module = { exports: {} };
  const { document, window } = parseHTML("<html><body><main></main></body></html>");
  t.after(installBoardGeometry(window));
  window.matchMedia = () => ({ matches: true });
  let hidden = false;
  Object.defineProperty(document, "hidden", { configurable: true, get: () => hidden });
  const storage = new Map();
  const localStorage = { getItem: () => null, setItem() {}, removeItem() {} };
  const globals = { window, document, HTMLElement: window.HTMLElement, Event: window.Event, IS_REACT_ACT_ENVIRONMENT: true,
    requestAnimationFrame: callback => setTimeout(callback, 0), cancelAnimationFrame: clearTimeout,
    getComputedStyle: () => ({ getPropertyValue: () => "", display: "block" }),
    ResizeObserver: class { observe() {} disconnect() {} }, localStorage,
    sessionStorage: { getItem: key => storage.get(key) ?? null, setItem: (key, value) => storage.set(key, value), removeItem: key => storage.delete(key) } };
  const before = Object.fromEntries(Object.keys(globals).map(key => [key, Object.getOwnPropertyDescriptor(globalThis, key)]));
  for (const [key, value] of Object.entries(globals)) Object.defineProperty(globalThis, key, { configurable: true, writable: true, value });
  new Function("require", "module", "exports", transform(bundle.text))(createRequire(import.meta.url), module, module.exports);
  const root = createRoot(document.querySelector("main"));
  t.after(async () => {
    await act(async () => root.unmount());
    for (const [key, descriptor] of Object.entries(before)) {
      if (descriptor) Object.defineProperty(globalThis, key, descriptor); else delete globalThis[key];
    }
  });
  const until = async (check, description) => {
    for (let tries = 0; tries < 150; tries++) {
      const value = check();
      if (value) return value;
      await act(async () => new Promise(resolve => setTimeout(resolve, 20)));
    }
    assert.fail(`Missing ${description}: ${document.body.textContent}`);
  };
  const button = (label, container = document) => [...container.querySelectorAll("button, a")].find(node => node.textContent.trim() === label);
  const click = async (label, container = document) => {
    const node = await until(() => button(label, container), label);
    await act(async () => node.click());
  };
  const paste = async (text, container = document) => {
    const textarea = await until(() => container.querySelector("textarea"), "paste field");
    await act(async () => { textarea.value = text; textarea.dispatchEvent(new window.Event("input", { bubbles: true })); });
  };
  return { document, window, storage, until, button, click, paste,
    clear: () => act(async () => root.render(null)),
    render: (name, props = {}) => act(async () => root.render(createElement(module.exports[name], props))),
    visibility: value => act(async () => { hidden = value; document.dispatchEvent(new window.Event("visibilitychange")); }) };
}
const opening = new Chess();
for (const move of ["e4", "e5"]) opening.move(move);
const fen = opening.fen();
const compared = new Chess();
for (const move of ["e4", "c5"]) compared.move(move);
const otherFen = compared.fen();
const origin = { id: "origin", color: "white", example_line: "Origin" };
const other = { id: "other", color: "white", example_line: "Other" };
const leftTarget = { card: "left", version: "v1" };
const rightTarget = { card: "right", version: "v2" };
const reply = value => Response.json(value);

test("Nearby comparison hands the complete branch draft to the exact origin repertoire editor", async t => {
  const screen = await mount(t, `
    import React from "react";
    import { Chess } from "chess.js";
    import { WorkspaceTools, useWorkspaceAnalysis } from "./src/opening_workspace.jsx";
    export function Nearby({ onEdit }) {
      const game = React.useMemo(() => new Chess(${JSON.stringify(fen)}), []);
      const route = { fen: game.fen(), moves: [] };
      const book = ${JSON.stringify(origin)};
      const analysis = useWorkspaceAnalysis({ game, route, book, dataset: "profile" });
      return React.createElement(WorkspaceTools, { game, analysis, book, dataset: "profile", practiceColor: "white", onMove: () => {},
        renderEditor: (target, handlers) => { onEdit(target, handlers.analysisDraft); return React.createElement("p", null, "Addressed editor"); } });
    }`);

  const calls = [];
  t.mock.method(globalThis, "fetch", async (path, request) => {
    const body = request?.body && JSON.parse(request.body);
    calls.push({ path, body });
    if (path.startsWith("/api/openings/repertoires")) return reply([origin, other]);
    if (path === "/api/openings/similar-moves" && body.nearby) return reply({ status: "ranked", nearby: [{ first_move: "g1f3", san: "Nf3", distance: 3,
      target: rightTarget, example: { fen: otherFen, position_id: "other-position" } }] });
    if (path === "/api/openings/consistency/reply") {
      assert.equal(body.repertoire, "origin");
      return reply({ kind: "saved", first_move: "f1c4", target: leftTarget });
    }
    if (path === "/api/openings/pgn") return reply({ main: { fen, moves: ["g1f3", "b8c6"] }, variations: [{ fen, moves: ["g1f3", "g8f6"] }] });
    return reply({ status: "unavailable" });
  });
  let draft;
  await screen.render("Nearby", { onEdit: (target, analysisDraft) => { draft = { target, analysisDraft }; } });
  await screen.click("Similar positions");
  const select = await screen.until(() => [...screen.document.querySelectorAll("select")].find(node => node.querySelector('option[value="other/white"]')), "other book");
  await act(async () => { select.querySelector('option[value="other/white"]').selected = true; select.dispatchEvent(new screen.window.Event("change", { bubbles: true })); });
  await screen.click("Nf3 · Distance 3");
  const article = await screen.until(() => screen.document.querySelector('section[aria-label="Compare positions"] article'), "current position");
  await screen.click("Analyze position", article);
  await screen.click("Paste PGN", article);
  await screen.paste("2. Nf3 Nc6 (2... Nf6)", article);
  await screen.click("Import PGN branches", article);
  await screen.click("Edit reply with draft branches", article);
  assert.deepEqual(draft, { target: { ...leftTarget, dataset: "profile" }, analysisDraft: { fen, moves: ["g1f3", "b8c6"],
    variations: [["g1f3", "g8f6"]], dataset: "profile", repertoire: "origin", color: "white" } });
  assert.ok(calls.some(call => call.path === "/api/openings/similar-moves" && !call.body.nearby && call.body.repertoire_id === "origin"));
});

test("Repertoire consistency opens a fresh addressed editor for the selected position and complete imported draft", async t => {
  const screen = await mount(t, 'import React from "react"; import { RepertoireConsistency } from "./src/repertoire_consistency.jsx"; import { Notifications } from "./src/notifications.jsx"; export function Review(props) { return React.createElement(Notifications, null, React.createElement(RepertoireConsistency, props)); }');
  const calls = [];
  const address = { basis: { selection: { dataset: "profile", repertoire: "other", color: "white" }, replies: 1, lines: 1 }, positions: ["left", "right"] };
  const pair = { address, distance: 1, replies: [{ fen, san: "Bc4", cross_san: "Nf3" }, { fen: otherFen, san: "Nf3", cross_san: "Bc4" }] };
  t.mock.method(globalThis, "fetch", async (path, request) => {
    const body = request?.body && JSON.parse(request.body);
    calls.push({ path, body });
    if (path === "/api/context") return reply({ dataset: "profile" });
    if (path.startsWith("/api/openings/repertoires")) return reply([other]);
    if (path === "/api/openings/consistency/disclosure") return reply({ dataset: "profile", disclosure_basis: "open" });
    if (path === "/api/openings/consistency/scan") return reply({ disclosure_basis: "open", positions: 2, matches: 1, pairs: [pair] });
    if (path === "/api/openings/consistency/routes") return reply({ lines: ["1. e4 e5 2. Bc4", "1. e4 c5 2. Nf3"], targets: [leftTarget, rightTarget], limited: false });
    if (path === "/api/openings/consistency/reply") assert.fail("A standalone comparison must use its exact pair address");
    if (path === "/api/openings/pgn") return reply({ main: { fen: otherFen, moves: ["g1f3", "b8c6"] }, variations: [{ fen: otherFen, moves: ["g1f3", "d7d6"] }] });
    return reply({ status: "unavailable" });
  });
  let handoff;
  await screen.render("Review", { renderEditor: (target, handlers) => {
    handoff = { target, draft: handlers.analysisDraft }; return createElement("p", null, "Addressed editor");
  }});
  const select = await screen.until(() => screen.document.querySelector('#repertoire-review-choice option[value="other/white"]'), "repertoire choice");
  await act(async () => { select.selected = true; select.closest("select").dispatchEvent(new screen.window.Event("change", { bubbles: true })); });
  await screen.click("Scan repertoire");
  const article = await screen.until(() => screen.document.querySelectorAll('.repertoire-review-boards article')[1], "second exact position");
  await screen.click("Analyze position", article);
  await screen.click("Paste PGN", article);
  await screen.paste("2. Nf3 Nc6 (2... d6)", article);
  await screen.click("Import PGN branches", article);
  await screen.click("Edit reply with draft branches", article);
  assert.deepEqual(calls.filter(call => call.path === "/api/openings/consistency/routes").map(call => call.body), [address, address]);
  assert.equal(calls.some(call => call.path === "/api/openings/consistency/reply"), false);
  assert.deepEqual(handoff, { target: { ...rightTarget, dataset: "profile" }, draft: { fen: otherFen, moves: ["g1f3", "b8c6"],
    variations: [["g1f3", "d7d6"]], dataset: "profile", repertoire: "other", color: "white" } });
});

for (const changedProfile of [false, true]) test(`Browse export conceals the saved tape and ${changedProfile ? "rejects a changed profile" : "restores the freshly authorized cursor"}`, async t => {
  const screen = await mount(t, 'export { OpeningBrowser } from "./src/opening_browser.jsx";');
  screen.storage.set("tempo-opening-browser", JSON.stringify({ dataset: "profile", game: ["e2e4", "e7e5"], gamePly: 2, selected: origin }));
  let dataset = "profile";
  let context;
  const requests = [];
  const imports = [];
  t.mock.method(globalThis, "fetch", (path, request) => {
    const body = request?.body && JSON.parse(request.body);
    if (path === "/api/openings/pgn") { imports.push(body); return reply({ status: "unavailable" }); }
    if (path === "/api/context") return new Promise(resolve => { context = resolve; });
    if (path === "/api/openings/browse") {
      requests.push(body);
      return reply({ kind: "page", disclosure_basis: "basis", replies_withheld: false,
        books: body.dataset === "profile" ? [{ repertoire: origin, matched: 4, in_book: true, next: [], lines: [{ id: "saved", name: "Saved example", moves: ["e2e4", "e7e5", "g1f3", "b8c6"] }] }] : [] });
    }
    return reply({ status: "unavailable" });
  });
  await screen.render("OpeningBrowser", { start: { dataset: "profile", book: origin,
    route: { fen: new Chess().fen(), moves: ["e2e4","e7e5","g1f3","b8c6"] } }, sounds: { cancel() {}, play() {} } });
  await screen.until(() => context, "initial context");
  await act(async () => context(reply({ dataset })));
  await screen.until(() => screen.button("2… Nc6"), "authorized saved reply");
  assert.ok(screen.button("2… Nc6"));
  assert.equal(screen.document.querySelectorAll("a.lichess-analysis-link").length, 1, "one Lichess handoff for the displayed position");
  await screen.click("Paste PGN");
  await act(async () => {
    const field = screen.document.querySelector(".analysis-pgn textarea");
    field.value = "3. Bc4";
    field.dispatchEvent(new screen.window.Event("input", { bubbles: true }));
  });
  await screen.click("Analyze on Lichess");
  await screen.visibility(true);
  assert.equal(screen.button("2… Nc6"), undefined, "saved tape must not remain disclosed while hidden");
  assert.equal(JSON.parse(screen.storage.get("tempo-opening-browser")).analysis, null, "saved tape cannot enter persistent browser storage");
  const count = requests.length;
  context = null;
  await screen.visibility(false);
  await screen.until(() => context, "fresh context");
  assert.equal(screen.button("2… Nc6"), undefined);
  if (changedProfile) dataset = "different";
  await act(async () => context(reply({ dataset })));
  await screen.until(() => requests.length > count, "fresh book request");
  if (changedProfile) {
    assert.equal(screen.button("2… Nc6"), undefined);
    assert.ok(requests.slice(count).every(request => request.dataset === "different" && !request.moves.includes("b8c6")));
  } else {
    await screen.until(() => screen.button("2… Nc6"), "restored authorized saved tape");
    assert.ok(screen.document.querySelector("textarea"), "the same Lichess handoff opens a paste field on return");
    await screen.click("Import PGN branches");
    assert.deepEqual(imports, [{ pgn: "3. Bc4", variations: true }], "the existing paste draft survives matching return");
  }
});

for (const outcome of ["authorized", "withheld", "unavailable", "context-unavailable", "different-profile"]) test(`Consistency review conceals its report during Lichess return and ${outcome}`, async t => {
  const screen = await mount(t, 'import React from "react"; import { RepertoireConsistency } from "./src/repertoire_consistency.jsx"; import { Notifications } from "./src/notifications.jsx"; export function Review() { return React.createElement(Notifications, null, React.createElement(RepertoireConsistency)); }');
  const address = { basis: { selection: { dataset: "profile", repertoire: "other", color: "white" }, replies: 1, lines: 1 }, positions: ["left", "right"] };
  const pair = { address, distance: 1, replies: [{ fen, san: "Bc4", cross_san: "Nf3" }, { fen: otherFen, san: "Nf3", cross_san: "Bc4" }] };
  const secondPair = { ...pair, address: { ...address, positions: ["left2", "right2"] }, replies: [{ ...pair.replies[0], san: "Qh5" }, pair.replies[1]] };
  const routes = { lines: ["1. e4 e5 2. Bc4", "1. e4 c5 2. Nf3"], targets: [leftTarget, rightTarget], limited: false };
  let returning = false;
  let contextResponse;
  let verification;
  let initialRoutes = 0;
  const calls = [];
  t.mock.method(globalThis, "fetch", (path, request) => {
    const body = request?.body && JSON.parse(request.body);
    calls.push({ path, body });
    if (path === "/api/context") return returning ? new Promise(resolve => { contextResponse = resolve; }) : reply({ dataset: "profile" });
    if (path.startsWith("/api/openings/repertoires")) return reply([other]);
    if (path === "/api/openings/consistency/disclosure") return reply({ dataset: "profile", disclosure_basis: "open" });
    if (path === "/api/openings/consistency/scan") return reply({ disclosure_basis: "open", positions: 4, matches: 2, pairs: [pair, secondPair] });
    if (path === "/api/openings/consistency/preview") return reply({ edit: body, impact: [] });
    if (path === "/api/openings/consistency/routes") {
      if (returning) return new Promise(resolve => { verification = resolve; });
      initialRoutes++;
      return reply(routes);
    }
    return reply({ status: "unavailable" });
  });
  await screen.render("Review");
  const option = await screen.until(() => screen.document.querySelector('#repertoire-review-choice option[value="other/white"]'), "repertoire choice");
  await act(async () => { option.selected = true; option.closest("select").dispatchEvent(new screen.window.Event("change", { bubbles: true })); });
  await screen.click("Scan repertoire");
  const article = await screen.until(() => screen.document.querySelectorAll('.repertoire-review-boards article')[1], "selected pair");
  await screen.click("Analyze position", article);
  await screen.click("Analyze on Lichess", article);
  await screen.paste("2. Nf3 Nc6", article);
  await screen.until(() => initialRoutes > 0, "initial addressed routes");
  assert.match(screen.document.body.textContent, /Qh5/);
  returning = true;
  await screen.visibility(true);
  assert.doesNotMatch(screen.document.body.textContent, /Bc4|Nf3|Qh5/);
  assert.equal(screen.document.querySelector("textarea"), null);
  const before = calls.length;
  await screen.visibility(false);
  await screen.until(() => contextResponse, "fresh profile");
  assert.doesNotMatch(screen.document.body.textContent, /Bc4|Nf3|Qh5/);
  assert.equal(calls.slice(before).filter(call => call.path === "/api/openings/consistency/routes").length, 0);
  await act(async () => contextResponse(outcome === "context-unavailable" ? Response.json({ error: "context unavailable" }, { status: 409 }) : reply({ dataset: outcome === "different-profile" ? "different" : "profile" })));
  if (outcome === "context-unavailable") {
    await screen.until(() => screen.button("Retry context"), "context retry");
    assert.equal(verification, undefined);
    assert.doesNotMatch(screen.document.body.textContent, /Bc4|Nf3|Qh5/);
    return;
  }
  if (outcome === "different-profile") {
    await screen.until(() => !screen.document.body.textContent.includes("Rechecking saved position disclosure"), "old report retired");
    assert.equal(verification, undefined);
    assert.doesNotMatch(screen.document.body.textContent, /Bc4|Nf3|Qh5/);
    return;
  }
  await screen.until(() => verification, "fresh addressed pair");
  assert.equal(screen.document.querySelector("textarea"), null);
  assert.equal(calls.slice(before).filter(call => /engine-moves|consistency\/engine/.test(call.path)).length, 0);
  assert.equal(calls.filter(call => call.path === "/api/openings/consistency/scan").length, 1);
  assert.deepEqual(calls.filter(call => call.path === "/api/openings/consistency/routes").at(-1).body, address);
  if (outcome === "authorized") {
    assert.ok(screen.button("Keep both replies"), "the authorized pair remains actionable while routes load");
    assert.ok(screen.button("Preview Bc4 in both"));
  }
  const failure = outcome === "withheld" ? "repertoire_reply_withheld" : "unavailable";
  await act(async () => verification(outcome === "authorized" ? reply(routes) : Response.json({ code: failure, message: failure }, { status: 409 })));
  if (outcome === "authorized") {
    const field = await screen.until(() => screen.document.querySelector("textarea"), "restored paste field");
    assert.ok(screen.button("Import PGN branches"), `Retained text: ${field.value} / ${field.textContent}`);
    await screen.click("Import PGN branches");
    assert.equal(calls.findLast(call => call.path === "/api/openings/pgn").body.pgn, "2. Nf3 Nc6");
    assert.match(screen.document.body.textContent, /Saved reply Nf3/);
    assert.ok(screen.button("Qh5 and Nf3"));
  } else {
    await screen.until(() => screen.button("Retry saved pair"), "explicit retry");
    assert.ok(screen.button("Qh5 and Nf3"));
    assert.doesNotMatch(screen.document.body.textContent, /Saved reply|1\. e4/);
    assert.equal(screen.document.querySelector("textarea"), null);
    assert.ok(screen.button("Keep both replies"));
    assert.ok(screen.button("Preview Nf3 in both"));
    await screen.click("Preview Bc4 in both");
    assert.deepEqual(calls.findLast(call => call.path.endsWith("/preview")).body, { address, keep: 0 });
    assert.ok(screen.button("Confirm and save"));
    assert.equal(calls.slice(before).filter(call => call.path.endsWith("/routes")).length, 1);
    assert.equal(calls.slice(before).filter(call => call.path.endsWith("/disclosure")).length, outcome === "withheld" ? 2 : 1);
    await screen.click("Cancel preview");
    await screen.click("Keep both replies");
    assert.equal(screen.button("Bc4 and Nf3"), undefined);
    assert.equal(screen.button("Qh5 and Nf3").getAttribute("aria-pressed"), "true");
  }
  assert.equal(calls.slice(before).filter(call => /stockfish|consistency\/engine/.test(call.path)).length, 0);
});

for (const withheld of [false, true]) test(`Nearby comparison Lichess return ${withheld ? "conceals withheld" : "restores authorized"} branch draft`, async t => {
  const screen = await mount(t, `
    import React from "react"; import { Chess } from "chess.js";
    import { WorkspaceTools, useWorkspaceAnalysis } from "./src/opening_workspace.jsx";
    export function Nearby({ visible }) {
      const game = React.useMemo(() => new Chess(${JSON.stringify(fen)}), []);
      const route = { fen: game.fen(), moves: [] };
      const book = ${JSON.stringify(origin)};
      const analysis = useWorkspaceAnalysis({ game, route, book, active: visible, dataset: "profile" });
      return React.createElement(WorkspaceTools, { visible, game, analysis, book, dataset: "profile", practiceColor: "white", onMove: () => {} });
    }`);
  let returning = false;
  let request;
  const calls = [];
  t.mock.method(globalThis, "fetch", (path, options) => {
    const body = options?.body && JSON.parse(options.body);
    calls.push({ path, body });
    if (path.startsWith("/api/openings/repertoires")) return reply([origin]);
    if (path === "/api/openings/similar-moves" && body.nearby) {
      const ranked = { status: "ranked", current: leftTarget, coverage: { first_move: "f1c4" }, nearby: [{ first_move: "g1f3", san: "Nf3", distance: 3,
        target: rightTarget, example: { fen: otherFen, position_id: "other-position" } }] };
      if (!returning) return reply(ranked);
      return new Promise(resolve => { request = () => resolve(reply(withheld ? { status: "withheld" } : ranked)); });
    }
    return reply({ status: "unavailable" });
  });
  await screen.render("Nearby", { visible: true });
  await screen.click("Similar positions");
  await screen.click("Nf3 · Distance 3");
  const article = await screen.until(() => screen.document.querySelector('section[aria-label="Compare positions"] article'), "current position");
  await screen.click("Analyze position", article);
  await screen.click("Analyze on Lichess", article);
  await screen.paste("2. Nf3 Nc6", article);
  returning = true;
  await screen.visibility(true);
  await screen.render("Nearby", { visible: false });
  assert.equal(screen.document.querySelector("textarea"), null);
  assert.doesNotMatch(screen.document.body.textContent, /Current position|Similar saved position/);
  await screen.visibility(false);
  assert.equal(screen.document.querySelector("textarea"), null);
  await screen.render("Nearby", { visible: true });
  await screen.until(() => request, "fresh similar positions lookup");
  assert.equal(screen.document.querySelector("textarea"), null);
  await act(async () => request());
  if (withheld) {
    await screen.until(() => screen.document.body.textContent.includes("hidden during your active Study"), "withheld disclosure");
    assert.equal(screen.document.querySelector("textarea"), null);
    assert.doesNotMatch(screen.document.body.textContent, /Current position|Similar saved position/);
  } else {
    const field = await screen.until(() => screen.document.querySelector('section[aria-label="Compare positions"] textarea'), "restored analysis paste");
    assert.ok(screen.button("Import PGN branches"), `Retained text: ${field.value} / ${field.textContent}`);
    await screen.click("Import PGN branches");
    assert.equal(calls.findLast(call => call.path === "/api/openings/pgn").body.pgn, "2. Nf3 Nc6");
  }
});

for (const outcome of ["authorized", "book-withheld", "basis-changed", "comparison-withheld", "different-profile"]) test(`Browse saved-tape nested Lichess handoff ${outcome}`, async t => {
  const screen = await mount(t, 'export { OpeningBrowser } from "./src/opening_browser.jsx";');
  screen.storage.set("tempo-opening-browser", JSON.stringify({ dataset: "profile", game: ["e2e4", "e7e5"], gamePly: 2, selected: origin }));
  const book = { kind: "page", disclosure_basis: "basis", replies_withheld: false, books: [{ repertoire: origin, matched: 4, in_book: true, next: [],
    lines: [{ id: "saved", name: "Saved example", moves: ["e2e4", "e7e5", "g1f3", "b8c6"] }] }] };
  const ranked = { status: "ranked", current: leftTarget, coverage: { first_move: "f1c4" }, nearby: [{ first_move: "g1f3", san: "Nf3", distance: 3,
    target: rightTarget, example: { fen: otherFen, position_id: "other-position" } }] };
  let returning = false;
  let contextResponse;
  let verifyBook;
  let verifyNearby;
  let bookVerified = false;
  const calls = [];
  t.mock.method(globalThis, "fetch", (path, request) => {
    const body = request?.body && JSON.parse(request.body);
    calls.push({ path, body });
    if (path === "/api/context") return returning ? new Promise(resolve => { contextResponse = resolve; }) : reply({ dataset: "profile" });
    if (path.startsWith("/api/openings/repertoires")) return reply([origin]);
    if (path === "/api/openings/browse") {
      if (body.dataset !== "profile") return reply({ ...book, books: [] });
      if (!returning || bookVerified) return reply(book);
      return new Promise(resolve => { verifyBook = () => {
        bookVerified = true;
        resolve(reply(outcome === "book-withheld" ? { ...book, replies_withheld: true, books: [] } : outcome === "basis-changed" ? { ...book, disclosure_basis: "new-basis" } : book));
      }; });
    }
    if (path === "/api/openings/similar-moves" && body.nearby) {
      if (!returning) return reply(ranked);
      return new Promise(resolve => { verifyNearby = () => resolve(reply(outcome === "comparison-withheld" ? { status: "withheld" } : ranked)); });
    }
    return reply({ status: "unavailable" });
  });
  await screen.render("OpeningBrowser", { start: { dataset: "profile", book: origin,
    route: { fen: new Chess().fen(), moves: ["e2e4","e7e5","g1f3","b8c6"] } }, sounds: { cancel() {}, play() {} } });
  await screen.until(() => screen.button("2… Nc6"), "authorized saved reply");
  await screen.click("Similar positions");
  await screen.click("Nf3 · Distance 3");
  const article = await screen.until(() => screen.document.querySelector('section[aria-label="Compare positions"] article'), "nested comparison position");
  await screen.click("Analyze position", article);
  await screen.click("Analyze on Lichess", article);
  await screen.paste("2. Nf3 Nc6", article);
  returning = true;
  await screen.visibility(true);
  assert.equal(screen.document.querySelector('section[aria-label="Compare positions"]'), null);
  assert.equal(screen.document.querySelector("textarea"), null);
  assert.equal(screen.button("2… Nc6"), undefined);
  assert.equal(JSON.parse(screen.storage.get("tempo-opening-browser")).analysis, null);
  const before = calls.length;
  await screen.visibility(false);
  await screen.until(() => contextResponse, "fresh context");
  assert.equal(screen.document.querySelector("textarea"), null);
  await act(async () => contextResponse(reply({ dataset: outcome === "different-profile" ? "different" : "profile" })));
  if (outcome === "different-profile") {
    await screen.until(() => calls.slice(before).find(call => call.path === "/api/openings/browse" && call.body.dataset === "different"), "different profile lookup");
    assert.equal(verifyBook, undefined);
    assert.equal(verifyNearby, undefined);
    assert.equal(screen.document.querySelector("textarea"), null);
    return;
  }
  await screen.until(() => verifyBook, "fresh saved tape authorization");
  assert.equal(calls.slice(before).some(call => call.path === "/api/openings/similar-moves" && call.body.nearby), false);
  assert.equal(screen.document.querySelector("textarea"), null);
  await act(async () => verifyBook());
  if (["book-withheld", "basis-changed"].includes(outcome)) {
    await screen.until(() => calls.slice(before).filter(call => call.path === "/api/openings/browse").length > 1, "ordinary local book lookup after withheld tape");
    assert.equal(verifyNearby, undefined);
    assert.equal(screen.document.querySelector("textarea"), null);
    assert.equal(screen.button("2… Nc6"), undefined);
    return;
  }
  await screen.until(() => verifyNearby, "fresh nested comparison authorization");
  assert.equal(screen.document.querySelector("textarea"), null);
  await act(async () => verifyNearby());
  if (outcome === "comparison-withheld") {
    await screen.until(() => screen.document.body.textContent.includes("hidden during your active Study"), "withheld comparison");
    assert.equal(screen.document.querySelector('section[aria-label="Compare positions"]'), null);
    assert.equal(screen.document.querySelector("textarea"), null);
  } else {
    const comparison = await screen.until(() => screen.document.querySelector('section[aria-label="Compare positions"] textarea'), "restored nested PGN");
    assert.ok(comparison);
    assert.equal(screen.document.querySelectorAll("textarea").length, 1, "nested export restores only its own paste field");
    await screen.click("Import PGN branches", comparison.closest('section[aria-label="Compare positions"]'));
    assert.equal(calls.findLast(call => call.path === "/api/openings/pgn").body.pgn, "2. Nf3 Nc6");
  }
});

test("Browse local analysis retains only its explicitly exported nested comparison through context refresh", async t => {
  const screen = await mount(t, 'export { OpeningBrowser } from "./src/opening_browser.jsx";');
  screen.storage.set("tempo-opening-browser", JSON.stringify({ dataset: "profile", game: ["e2e4", "e7e5"], gamePly: 2, selected: origin }));
  let returning = false;
  let contextResponse;
  let verifyNearby;
  const calls = [];
  t.mock.method(globalThis, "fetch", (path, request) => {
    const body = request?.body && JSON.parse(request.body);
    calls.push({ path, body });
    if (path === "/api/context") return returning ? new Promise(resolve => { contextResponse = resolve; }) : reply({ dataset: "profile" });
    if (path.startsWith("/api/openings/repertoires")) return reply([origin]);
    if (path === "/api/openings/browse") return reply({ kind: "page", disclosure_basis: "basis", replies_withheld: false,
      books: [{ repertoire: origin, matched: 2, next: [], lines: [] }] });
    if (path === "/api/openings/similar-moves" && body.nearby) {
      const ranked = { status: "ranked", current: leftTarget, coverage: { first_move: "f1c4" }, nearby: [{ first_move: "g1f3", san: "Nf3", distance: 3,
        target: rightTarget, example: { fen: otherFen, position_id: "other-position" } }] };
      if (!returning) return reply(ranked);
      return new Promise(resolve => { verifyNearby = () => resolve(reply(ranked)); });
    }
    return reply({ status: "unavailable" });
  });
  await screen.render("OpeningBrowser", { sounds: { cancel() {}, play() {} } });
  await screen.click("Analyze position");
  await screen.click("Similar positions");
  await screen.click("Nf3 · Distance 3");
  const article = await screen.until(() => screen.document.querySelector('section[aria-label="Compare positions"] article'), "nested comparison position");
  await screen.click("Analyze position", article);
  await screen.click("Analyze on Lichess", article);
  await screen.paste("2. Nf3 Nc6", article);
  returning = true;
  await screen.visibility(true);
  assert.equal(screen.document.querySelector("textarea"), null);
  await screen.visibility(false);
  await screen.until(() => contextResponse, "fresh context");
  assert.equal(verifyNearby, undefined);
  await act(async () => contextResponse(reply({ dataset: "profile" })));
  await screen.until(() => verifyNearby, "fresh local comparison authorization");
  assert.equal(screen.document.querySelector("textarea"), null);
  await act(async () => verifyNearby());
  const field = await screen.until(() => screen.document.querySelector('section[aria-label="Compare positions"] textarea'), "restored local comparison paste");
  await screen.click("Import PGN branches", field.closest('section[aria-label="Compare positions"]'));
  assert.equal(calls.findLast(call => call.path === "/api/openings/pgn").body.pgn, "2. Nf3 Nc6");
});

test("Repertoire consistency refuses authoring when the displayed pair revision is stale", async t => {
  const screen = await mount(t, 'import React from "react"; import { RepertoireConsistency } from "./src/repertoire_consistency.jsx"; import { Notifications } from "./src/notifications.jsx"; export function Review(props) { return React.createElement(Notifications, null, React.createElement(RepertoireConsistency, props)); }');
  const address = { basis: { selection: { dataset: "profile", repertoire: "other", color: "white" }, replies: 1, lines: 1 }, positions: ["left", "right"] };
  const pair = { address, distance: 1, replies: [{ fen, san: "Bc4", cross_san: "Nf3" }, { fen: otherFen, san: "Nf3", cross_san: "Bc4" }] };
  let routes = 0;
  let handedOff;
  let unversioned = 0;
  t.mock.method(globalThis, "fetch", async (path, request) => {
    if (path === "/api/context") return reply({ dataset: "profile" });
    if (path.startsWith("/api/openings/repertoires")) return reply([other]);
    if (path === "/api/openings/consistency/disclosure") return reply({ dataset: "profile", disclosure_basis: "open" });
    if (path === "/api/openings/consistency/scan") return reply({ disclosure_basis: "open", positions: 2, matches: 1, pairs: [pair] });
    if (path === "/api/openings/consistency/routes") {
      assert.deepEqual(JSON.parse(request.body), address);
      if (++routes === 1) return reply({ lines: ["1. e4 e5 2. Bc4", "1. e4 c5 2. Nf3"], targets: [leftTarget, rightTarget], limited: false });
      return Response.json({ code: "stale_repertoire_review", error: "Saved pair changed." }, { status: 409 });
    }
    if (path === "/api/openings/consistency/reply") { unversioned++; return reply({ kind: "saved", target: { ...rightTarget, version: "newer" } }); }
    if (path === "/api/openings/pgn") return reply({ main: { fen: otherFen, moves: ["g1f3", "d7d6"] }, variations: [] });
    return reply({ status: "unavailable" });
  });
  await screen.render("Review", { renderEditor: target => { handedOff = target; return createElement("p", null, "Unsafe editor"); } });
  const option = await screen.until(() => screen.document.querySelector('#repertoire-review-choice option[value="other/white"]'), "repertoire choice");
  await act(async () => { option.selected = true; option.closest("select").dispatchEvent(new screen.window.Event("change", { bubbles: true })); });
  await screen.click("Scan repertoire");
  const article = await screen.until(() => screen.document.querySelectorAll('.repertoire-review-boards article')[1], "saved position");
  await screen.click("Analyze position", article);
  await screen.click("Paste PGN", article);
  await screen.paste("2. Nf3 d6", article);
  await screen.click("Import PGN branches", article);
  await screen.click("Edit reply with draft branches", article);
  assert.equal(handedOff, undefined, "a stale pair cannot open a new reply version");
  assert.equal(unversioned, 0);
  await screen.until(() => screen.button("Retry saved pair"), "stale pair refusal");
  assert.equal(screen.document.querySelector("textarea"), null);
  assert.doesNotMatch(screen.document.body.textContent, /Bc4|Nf3/);
  assert.equal(screen.button("Keep both replies"), undefined);
  assert.ok(routes >= 2);
});

for (const failure of ["context", "pair"]) test(`Standalone consistency editor retains its draft through ${failure} failure and retry`, async t => {
  const screen = await mount(t, `import React from "react"; import { RepertoireConsistency } from "./src/repertoire_consistency.jsx";
    import { Notifications } from "./src/notifications.jsx"; import { renderComparisonEditor } from "./src/edit_opening.jsx";
    export function Review() { return React.createElement(Notifications, null, React.createElement(RepertoireConsistency, {
      renderEditor: (target, handlers) => renderComparisonEditor(target, { ...handlers, sounds: { cancel() {}, play() {} }, onAuthor() {} }) })); }`);
  const address = { basis: { selection: { dataset: "profile", repertoire: "other", color: "white" }, replies: 1, lines: 1 }, positions: ["left", "right"] };
  const pair = { address, distance: 1, replies: [{ fen, san: "Bc4", cross_san: "Nf3" }, { fen: otherFen, san: "Nf3", cross_san: "Bc4" }] };
  const routes = { lines: ["1. e4 e5 2. Bc4", "1. e4 c5 2. Nf3"], targets: [leftTarget, rightTarget], limited: false };
  const line = { kind: "editable", dataset: "profile", id: "right-line", name: "Right line", ply: 2, start_at: 0,
    repertoire_id: other.id, color: "white", revision: 3, route: { fen: new Chess().fen(), moves: ["e2e4", "c7c5", "g1f3", "b8c6"] } };
  let returning = false;
  let failureRemaining = true;
  let editorReads = 0;
  const calls = [];
  t.mock.method(globalThis, "fetch", async (path, request) => {
    const url = new URL(path, "https://tempo.test");
    const body = request?.body && JSON.parse(request.body);
    calls.push({ path: url.pathname, body });
    if (url.pathname === "/api/context") {
      if (returning && failure === "context" && failureRemaining) { failureRemaining = false; return Response.json({ error: "Profile check unavailable" }, { status: 503 }); }
      return reply({ dataset: "profile" });
    }
    if (url.pathname === "/api/openings/repertoires") return reply([other]);
    if (url.pathname === "/api/openings/consistency/disclosure") return reply({ dataset: "profile", disclosure_basis: "open" });
    if (url.pathname === "/api/openings/consistency/scan") return reply({ disclosure_basis: "open", positions: 2, matches: 1, pairs: [pair] });
    if (url.pathname === "/api/openings/consistency/routes") {
      assert.deepEqual(body, address);
      if (returning && failure === "pair" && failureRemaining) { failureRemaining = false; return Response.json({ error: "Pair check unavailable" }, { status: 503 }); }
      return reply(routes);
    }
    if (url.pathname === "/api/openings/edit") {
      assert.equal(url.searchParams.get("card"), rightTarget.card);
      assert.equal(url.searchParams.get("version"), rightTarget.version);
      editorReads++;
      return reply(line);
    }
    if (url.pathname === "/api/openings/pgn") return reply({ main: { fen: otherFen, moves: ["g1f3", "d7d6"] }, variations: [] });
    return reply({ status: "unavailable" });
  });
  await screen.render("Review");
  const option = await screen.until(() => screen.document.querySelector('#repertoire-review-choice option[value="other/white"]'), "repertoire choice");
  await act(async () => { option.selected = true; option.closest("select").dispatchEvent(new screen.window.Event("change", { bubbles: true })); });
  await screen.click("Scan repertoire");
  const article = await screen.until(() => screen.document.querySelectorAll('.repertoire-review-boards article')[1], "saved position");
  await screen.click("Analyze position", article);
  await screen.click("Paste PGN", article);
  await screen.paste("2. Nf3 d6", article);
  await screen.click("Import PGN branches", article);
  await screen.click("Edit reply with draft branches", article);
  const editor = await screen.until(() => screen.document.querySelector('section[aria-label="Edit repertoire line"]'), "addressed editor");
  await screen.click("Analyze on Lichess", editor);
  const field = await screen.until(() => editor.querySelector('.analysis-pgn textarea'), "editor paste");
  await act(async () => { field.value = "3. d4"; field.dispatchEvent(new screen.window.Event("input", { bubbles: true })); });
  returning = true;
  await screen.visibility(true);
  assert.equal(screen.document.querySelector("textarea"), null);
  const before = editorReads;
  await screen.visibility(false);
  const retry = failure === "context" ? "Retry context" : "Retry saved pair";
  await screen.until(() => screen.button(retry), "parent retry control");
  assert.ok(screen.button("Back to comparison"));
  assert.equal(screen.document.querySelector("textarea"), null);
  assert.equal(editorReads, before, "parent authorization gates the addressed editor read");
  await screen.click(retry);
  const restored = await screen.until(() => screen.document.querySelector('section[aria-label="Edit repertoire line"] .analysis-pgn textarea'), "restored editor paste");
  await screen.click("Import PGN branches", restored.closest('section[aria-label="Edit repertoire line"]'));
  assert.equal(calls.findLast(call => call.path === "/api/openings/pgn").body.pgn, "3. d4");
  assert.equal(editorReads, before + 1);
});


for (const covered of [false, true]) test(`Browse hands off all imported leaves from their shared lead-in when the main is ${covered ? "covered" : "divergent"}`, async t => {
  const screen = await mount(t, 'export { OpeningBrowser } from "./src/opening_browser.jsx";');
  const main = ["e2e4", "e7e5", "g1f3", covered ? "b8c6" : "d7d6", covered ? "f1c4" : "d2d4"];
  const sibling = ["e2e4", "c7c5", "g1f3"];
  const saved = ["e2e4", "e7e5", "g1f3", "b8c6", "f1c4"];
  screen.storage.set("tempo-opening-browser", JSON.stringify({ dataset: "profile", game: ["e2e4"], gamePly: 1, selected: origin }));
  let handoff;
  t.mock.method(globalThis, "fetch", (path, request) => {
    const body = request?.body && JSON.parse(request.body);
    if (path === "/api/context") return reply({ dataset: "profile" });
    if (path === "/api/openings/browse") {
      const matched = body.moves.findIndex((move, index) => saved[index] !== move);
      return reply({ kind: "page", disclosure_basis: "basis", replies_withheld: false,
        books: [{ repertoire: origin, matched: matched < 0 ? body.moves.length : matched, next: [], lines: [] }] });
    }
    if (path === "/api/openings/pgn") return reply({ main: { fen: "", moves: main }, variations: [{ fen: "", moves: sibling }] });
    return reply({ status: "unavailable" });
  });
  await screen.render("OpeningBrowser", { sounds: { cancel() {}, play() {} }, onDraft: draft => { handoff = draft; } });
  await screen.click("Analyze position");
  await screen.click("Paste PGN");
  await screen.paste("1. e4 e5 (1... c5 2. Nf3) 2. Nf3");
  await screen.click("Import PGN branches");
  await screen.until(() => screen.button("Add branches to repertoire"), "complete authoring action");
  await screen.click("1. e4");
  await screen.until(() => screen.button("Add branches to repertoire") && !screen.button("Add branches to repertoire").disabled, "authorized source at rewound cursor");
  await screen.click("Add branches to repertoire");
  assert.equal(handoff.analysisRef, null, "fresh Browse authoring is independent of Study");
  assert.deepEqual(handoff.moves, main);
  assert.deepEqual(handoff.variations, [sibling]);
  assert.equal(handoff.start_at, 1);
  assert.deepEqual(handoff.destination, origin);
});

for (const compact of [false, true]) for (const allowContinuation of [true, false]) {
  test(`PGN anchor capability controls bare legal moves independently of wording and layout (${allowContinuation}, ${compact})`, async t => {
    const screen = await mount(t, 'export { WorkspacePgnImport } from "./src/opening_workspace.jsx";',
      source => source.replaceAll("Every PGN branch must continue the original analysis position.", "Wrong starting board."));
    const moves = ["e2e4", "e7e5"];
    const imported = [];
    const calls = [];
    t.mock.method(globalThis, "fetch", async (path, request) => {
      assert.equal(path, "/api/openings/pgn");
      const { pgn } = JSON.parse(request.body);
      calls.push(pgn);
      return reply({ main: { fen: pgn === "Nf3" ? "" : fen, moves: ["g1f3"] }, variations: [] });
    });
    await screen.render("WorkspacePgnImport", {
      route: { fen: new Chess().fen(), moves }, color: "white", compact, allowContinuation,
      onImport: branch => imported.push(branch),
    });
    await screen.click("Paste PGN");
    await screen.paste("Nf3");
    await screen.click("Import PGN branches");
    if (allowContinuation) {
      assert.deepEqual(calls, ["Nf3", `[SetUp "1"]\n[FEN "${fen}"]\n\nNf3`]);
      assert.deepEqual(imported, [[...moves, "g1f3"]]);
    } else {
      assert.deepEqual(calls, ["Nf3"]);
      assert.deepEqual(imported, []);
      assert.equal(screen.document.querySelector('[role="alert"]').textContent, "Wrong starting board.");
    }
  });
}

for (const oversized of ["main", "variation"]) {
  test(`anchored PGN preserves a ${oversized} beyond 1024 plies`, async t => {
    const screen = await mount(t, 'export { WorkspacePgnImport } from "./src/opening_workspace.jsx";');
    const board = new Chess();
    board.move("e4");
    const anchor = { fen: new Chess().fen(), moves: ["e2e4"] };
    const draft = { moves: anchor.moves, variations: [["e2e4", "c7c5"]] };
    const cycle = ["g8f6", "g1f3", "f6g8", "f3g1"];
    const fragment = Array.from({ length: 1024 }, (_, i) => cycle[i % cycle.length]);
    const short = { fen: board.fen(), moves: ["e7e5"] };
    const attempts = [];
    t.mock.method(globalThis, "fetch", async (path, request) => {
      assert.equal(path, "/api/openings/pgn");
      const { pgn } = JSON.parse(request.body);
      attempts.push(pgn);
      const long = { fen: board.fen(), moves: pgn === "corrected" ? fragment.slice(0, -1) : fragment };
      return reply(oversized === "main"
        ? { main: long, variations: [short] } : { main: short, variations: [long] });
    });
    await screen.render("WorkspacePgnImport", {
      route: anchor, color: "white", compact: true, allowContinuation: true,
      onImport: (moves, variations) => Object.assign(draft, { moves, variations }),
    });
    await screen.click("Paste PGN");
    await screen.paste("too long");
    await screen.click("Import PGN branches");
    const imported = [draft.moves, ...draft.variations];
    assert.deepEqual(imported[oversized === "main" ? 0 : 1], [...anchor.moves, ...fragment]);
    assert.deepEqual(imported[oversized === "main" ? 1 : 0], ["e2e4", "e7e5"]);
    assert.equal(screen.document.querySelector('[role="alert"]'), null);
    assert.ok(screen.button("View imported branch 1"));
    await screen.paste("corrected");
    await screen.click("Import PGN branches");
    assert.deepEqual(attempts, ["too long", "corrected"]);
    assert.equal(screen.document.querySelector('[role="alert"]'), null);
    const branches = [draft.moves, ...draft.variations];
    assert.deepEqual(branches[oversized === "main" ? 0 : 1], [...anchor.moves, ...fragment.slice(0, -1)]);
    assert.deepEqual(branches[oversized === "main" ? 1 : 0], ["e2e4", "e7e5"]);
  });
}

test("editing an imported PGN continues from the visible board", async t => {
  const screen = await mount(t, 'export { WorkspacePgnImport } from "./src/opening_workspace.jsx";');
  const prefix = ["e2e4", "e7e5"];
  let moves = prefix;
  const render = () => screen.render("WorkspacePgnImport", {
    route: { fen: new Chess().fen(), moves }, color:"white", compact:true, allowContinuation:true,
    onImport: branch => { moves = branch; },
  });
  t.mock.method(globalThis, "fetch", async (path, request) => {
    const { pgn } = JSON.parse(request.body);
    const root = pgn.match(/\[FEN "([^"]+)"/)?.[1] ?? "";
    return reply({main:{fen:root, moves:pgn.endsWith("d4") ? ["d2d4"] : ["g1f3","b8c6"]}, variations:[]});
  });
  await render();
  await screen.click("Paste PGN");
  for (const text of ["Nf3 Nc6", "d4"]) {
    await screen.paste(text);
    await screen.click("Import PGN branches");
    await render();
  }
  assert.deepEqual(moves, [...prefix, "g1f3", "b8c6", "d2d4"]);
});

for (const changed of [false, true]) test(`Study analysis opens a Black draft and ${changed ? "blocks a changed profile" : "keeps the issued profile"}`, async t => {
  const screen = await mount(t, `
    export { CardAnalysis } from "./src/card_analysis.jsx";
    import React from "react";
    import { Openings as Library } from "./src/library.jsx";
    import { Notifications } from "./src/notifications.jsx";
    export const Openings = props => React.createElement(Notifications, null, React.createElement(Library, props));
  `);
  const board = new Chess();
  board.move("e4");
  const route = { fen: board.fen(), moves: ["c7c5"] };
  const channels = new Set();
  const originalChannel = globalThis.BroadcastChannel;
  t.after(() => { globalThis.BroadcastChannel = originalChannel; });
  globalThis.BroadcastChannel = class {
    constructor(name) { if (name === "tempo-opening-disclosure") channels.add(this); }
    close() { channels.delete(this); }
    postMessage() {}
  };
  const hint = () => act(async () => { for (const channel of [...channels]) channel.onmessage(); });
  let basis = "open", poll, parked;
  const arm = globalThis.setTimeout;
  t.mock.method(globalThis, "setTimeout", (callback, delay, ...args) => {
    if (delay === 5000 && callback.name === "poll") { poll = callback; return; }
    return arm(callback, delay, ...args);
  });
  const calls = [];
  t.mock.method(globalThis, "fetch", async path => {
    const { pathname } = new URL(path, "https://tempo.test");
    calls.push(pathname);
    if (pathname === "/api/openings/consistency/disclosure") return reply({ dataset: "issued", disclosure_basis: basis });
    if (pathname === "/api/study/card-analysis") return reply(basis === "blind" ? { dataset: "issued", withheld: true } : {
      dataset: "issued", boards: [{ route, color: "black", ply: 0 }],
    });
    if (pathname === "/api/context") return reply({ dataset: changed ? "other" : "issued" });
    if (pathname === "/api/openings/repertoires") return reply([]);
    return reply({ status: "unavailable" });
  });
  const sounds = { cancel() {}, play() {} };
  let draft;
  const author = line => { draft = { ...line, continuationId: "draft" }; };
  await screen.render("CardAnalysis", {
    opened: { ref: { dataset: "issued", kind: "tactic", id: 11 } },
    sounds, close() {}, onAuthor: author,
  });
  await screen.click("Add analysis line to repertoire");
  const renderDraft = fromGame => screen.render("Openings", { fromGame, sounds,
    onContinuationDraft: line => { parked = JSON.parse(JSON.stringify(line)); } });
  await renderDraft(draft);
  if (!changed) {
    const concealed = () => {
      assert.doesNotMatch(screen.document.body.textContent, /c5|New line from Study/);
      assert.ok(!screen.button("Save opening"));
    };
    assert.match(screen.document.body.textContent, /c5/);
    const name = () => screen.button("Save opening").closest("form").querySelector("input");
    await act(async () => {
      name().value = "My Sicilian";
      name().dispatchEvent(new screen.window.Event("input", { bubbles: true }));
    });
    basis = "blind";
    await hint();
    concealed();
    await screen.visibility(true);
    concealed();
    await screen.visibility(false);
    concealed();
    basis = "settled";
    await act(async () => poll());
    assert.match(screen.document.body.textContent, /c5/);
    assert.equal(name().value, "My Sicilian");
    assert.deepEqual(parked.analysisRef, { dataset: "issued", kind: "tactic", id: 11 });
    await screen.clear();
    basis = "blind";
    await renderDraft(parked);
    concealed();
    basis = "settled";
    await hint();
    assert.match(screen.document.body.textContent, /c5/);
    assert.equal(name().value, "My Sicilian");
  }
  if (changed) assert.match(screen.document.body.textContent, /belongs to another Tempo profile/);
  assert.match(screen.document.body.textContent, /You’ll practise Black’s moves/);
  assert.match(screen.document.body.textContent, /New line from Study/);
  assert.deepEqual(draft, { ...route, start_at: 0, variations: [], dataset: "issued",
    color: "black", source: "study", analysisRef: { dataset: "issued", kind: "tactic", id: 11 }, continuationId: "draft" });
  const select = screen.button("Save opening").closest("form").querySelector("select");
  assert.equal(select.disabled, changed);
  assert.equal(calls.includes("/api/openings/repertoires"), !changed);
  assert.ok(screen.button("Save opening").disabled, "no repertoire has been chosen yet");
  await act(async () => {
    select.querySelector('option[value="new"]').selected = true;
    select.dispatchEvent(new screen.window.Event("change", { bubbles: true }));
  });
  assert.equal(screen.button("Save opening").disabled, changed);
  assert.equal(calls.includes("/api/openings"), false);
});

async function libraryScreen(t) {
  const screen = await mount(t, `
    export { CardAnalysis } from "./src/card_analysis.jsx";
    import React from "react";
    import { Openings } from "./src/library.jsx";
    import { Notifications } from "./src/notifications.jsx";
    export const Library = props => React.createElement(Notifications, null, React.createElement(Openings, props));
  `);
  const dataset = "issued";
  const sounds = { play() {}, cancel() {} };
  const draft = { dataset, continuationId: "draft", source: "browser",
    fen, moves: ["g1f3"], color: "white", start_at: 0, destination: "new" };
  return { screen, dataset, sounds, draft };
}

for (const observer of [true, false]) for (const decode of [false, true]) {
  test(`Library remount holds ${observer ? "workspace disclosure" : "issued detail"} through ${decode ? "decode" : "fetch"}`, async t => {
    const { screen, dataset, sounds, draft } = await libraryScreen(t);
    const ref = { dataset, kind: "opening", id: 15, revision: 2 };
    const proof = { dataset, disclosure_basis: "open", legacy_drafts_allowed: true };
    const detail = { dataset, boards: [{ route: { fen, moves: draft.moves }, color: "white", ply: 0 }] };
    const held = Promise.withResolvers();
    let deadline;
    const arm = globalThis.setTimeout;
    t.mock.method(globalThis, "setTimeout", (callback, delay, ...args) => {
      if (delay === 1000) deadline = callback;
      return arm(callback, delay, ...args);
    });
    let expire;
    const signals = [];
    let other = 0;
    t.mock.method(globalThis, "fetch", async (path, { signal }) => {
      const { pathname, searchParams } = new URL(path, "https://tempo.test");
      if (pathname === "/api/context") return reply({ dataset });
      if (pathname === "/api/openings/repertoires") return reply([]);
      if (pathname === "/api/openings/consistency/disclosure") {
        if (!observer) return reply(proof);
      } else if (pathname === "/api/study/card-analysis") {
        if (searchParams.get("revision") !== "2") {
          other++;
          return reply({ dataset, withheld: true });
        }
      } else return reply({ status: "unavailable" });
      signals.push(signal);
      if (signals.length === 1) {
        expire = deadline;
        return decode ? { ok: true, json: () => held.promise } : held.promise;
      }
      if (signals.length === 2) return reply(observer ? { ...proof, legacy_drafts_allowed: false } : { dataset, withheld: true });
      return reply(observer ? proof : detail);
    });
    const open = () => screen.render("Library", { sounds, fromGame: observer ? draft : { ...draft, analysisRef: ref } });
    await open();
    assert.equal(signals.length, 1);
    if (decode) {
      await act(async () => expire());
      assert.equal(signals[0].reason.name, "TimeoutError");
    }
    await screen.clear();
    assert.ok(signals[0].aborted);
    if (!observer) {
      const analyze = ref => screen.render("CardAnalysis", { opened: { ref }, sounds, close() {} });
      await analyze({ ...ref, revision: 3 });
      assert.equal(other, 1, "an unrelated revision can load immediately");
      await analyze(ref);
      assert.equal(signals.length, 1, "Study and Library share the same issued address");
      await screen.clear();
    }
    for (let i = 0; i < 5; i++) {
      await open();
      await screen.clear();
    }
    await open();
    assert.equal(signals.length, 1);
    const stale = observer ? proof : detail;
    await act(async () => held.resolve(decode ? stale : reply(stale)));
    assert.equal(signals.length, 2, "one fresh read after settlement");
    assert.doesNotMatch(screen.document.body.textContent, /Nf3/);
    await screen.clear();
    await open();
    assert.equal(signals.length, 3);
    assert.match(screen.document.body.textContent, /Nf3/);
  });
}

test("Library rechecks a parked editor and its issued source before showing saved branches", async t => {
  const { screen, dataset, sounds, draft } = await libraryScreen(t);
  const analysisRef = { dataset, kind: "opening", id: 15, revision: 2 };
  const savedRef = { dataset, kind: "edit", card: "saved", version: "v3", id: "line", revision: 3 };
  const saveRequest = { dataset, request: "pending", name: "Nf3", color: draft.color, route: { fen, moves: draft.moves },
    start_at: 0, destination: { kind: "new" } };
  let revision = 4;
  let withheld = false;
  let writes = 0;
  const addressed = [];
  t.mock.method(globalThis, "fetch", async (path, init) => {
    if (init.body) writes++;
    const { pathname, searchParams } = new URL(path, "https://tempo.test");
    if (pathname === "/api/context") return reply({ dataset });
    if (pathname === "/api/openings/repertoires") return reply([]);
    if (pathname === "/api/openings/consistency/disclosure") return reply({ dataset, disclosure_basis: "unrelated", legacy_drafts_allowed: false });
    if (pathname === "/api/study/card-analysis") return reply({ dataset, withheld, boards: [{ route: { fen, moves: draft.moves } }] });
    if (pathname === "/api/openings/edit") {
      addressed.push(Object.fromEntries(searchParams));
      return reply({ kind: "editable", dataset, id: savedRef.id, revision });
    }
    return reply({ status: "unavailable" });
  });
  const open = () => screen.render("Library", { sounds, fromGame: { ...draft, savedRef, analysisRef, saveRequest } });
  await open();
  assert.deepEqual(addressed, [{ dataset, card: "saved", version: "v3" }]);
  assert.doesNotMatch(screen.document.body.textContent, /Nf3/);
  assert.ok(screen.button("Retry save"));
  await screen.clear();
  revision = 3;
  withheld = true;
  await open();
  assert.doesNotMatch(screen.document.body.textContent, /Nf3/);
  assert.ok(screen.button("Retry save"));
  withheld = false;
  await screen.visibility(true);
  await screen.visibility(false);
  assert.match(screen.document.body.textContent, /Nf3/);
  assert.equal(writes, 0);
});

test("Library protects addressed opening handoffs and legacy Study saves without gating ordinary authoring", async t => {
  const { screen, dataset, sounds, draft } = await libraryScreen(t);
  let unrestricted = false;
  const calls = [];
  t.mock.method(globalThis, "fetch", async path => {
    const { pathname, searchParams } = new URL(path, "https://tempo.test");
    calls.push(pathname);
    if (pathname === "/api/context") return reply({ dataset });
    if (pathname === "/api/openings/repertoires") return reply([]);
    if (pathname === "/api/openings/consistency/disclosure") return reply({ dataset,
      disclosure_basis: unrestricted ? "open" : "blind", legacy_drafts_allowed: unrestricted });
    if (pathname === "/api/study/card-analysis") {
      calls.push(Object.fromEntries(searchParams));
      return reply({ dataset, withheld: true });
    }
    return reply({ status: "unavailable" });
  });
  await screen.render("Library", { sounds, fromGame: { ...draft, analysisRef: { dataset, kind: "opening", id: 15, revision: 2 } } });
  assert.doesNotMatch(screen.document.body.textContent, /Nf3/);
  assert.deepEqual(calls.find(value => typeof value === "object"), { dataset, kind: "opening", id: "15", revision: "2" });
  await screen.clear();
  const saveRequest = { dataset, request: "pending", name: "Nf3", color: draft.color, route: { fen, moves: draft.moves },
    start_at: 0, destination: { kind: "new" } };
  await screen.render("Library", { sounds, fromGame: { ...draft, source: "study", saveRequest } });
  assert.doesNotMatch(screen.document.body.textContent, /Nf3/);
  assert.ok(screen.button("Retry save"));
  assert.ok(!screen.button("Discard line draft"));
  await screen.clear();
  await screen.render("Library", { sounds, fromGame: draft });
  assert.doesNotMatch(screen.document.body.textContent, /Nf3/, "predecessor Browser draft has no issued address");
  unrestricted = true;
  await screen.visibility(true);
  await screen.visibility(false);
  assert.match(screen.document.body.textContent, /Nf3/);
  await screen.clear();
  unrestricted = false;
  const before = calls.length;
  await screen.render("Library", { sounds, fromGame: { ...draft, analysisRef: null } });
  assert.match(screen.document.body.textContent, /Nf3/);
  assert.equal(calls.filter(path => path === "/api/study/card-analysis").length, 1);
  assert.equal(calls.slice(before).filter(path => path === "/api/openings/consistency/disclosure").length, 0);
  assert.ok(!calls.includes("/api/openings"));
});

for (const practice of [false, true]) test(`Visible ${practice ? "graded practice" : "similar positions"} follows Study disclosure through missed and overlapping hints`, t => exerciseDisclosure(t, practice));
for (const operation of ["routes","offers"]) {
  for (const decode of [false,true]) {
    test(`Consistency holds physical ${operation} ${decode ? "decode" : "fetch"}`,
      t => exerciseDisclosure(t, false, operation, decode));
  }
}

async function exerciseDisclosure(t, practice, operation, decode) {
  const screen = await mount(t, 'import React from "react"; import { RepertoireConsistency } from "./src/repertoire_consistency.jsx"; import { Notifications } from "./src/notifications.jsx"; export function Review() { return React.createElement(Notifications, null, React.createElement(RepertoireConsistency)); }');
  const channels = new Set();
  const originalChannel = globalThis.BroadcastChannel;
  t.after(() => { globalThis.BroadcastChannel = originalChannel; });
  globalThis.BroadcastChannel = class {
    constructor(name) { if (name === "tempo-opening-disclosure") channels.add(this); }
    close() { channels.delete(this); }
    postMessage() {}
  };
  const hint = () => act(async () => { for (const c of [...channels]) c.onmessage(); });
  const dataset = "profile";
  const address = { basis: { selection: { dataset, repertoire: "other", color: "white" }, replies: 1, lines: 1 }, positions: ["left", "right"] };
  const start = { dataset, request: "exact", address };
  const pair = { address, distance: 1, replies: [{ fen, san: "Bc4" }, { fen: otherFen, san: "Nf3" }] };
  const unrelated = { ...pair, address: { ...address, positions: ["x", "y"] }, replies: [{ fen, san: "Qh5" }, pair.replies[1]] };
  // A corrected miss waits for Continue. An all-correct pair advances on its own.
  const graded = { dataset, contrast: { id: 1, practice: true, revision: 2, phase: "complete", passed: false, color: "white",
    boards: [fen, otherFen].map((fen, i) => {
      const answer = i ? "g1f3" : "f1c4";
      return { fen, answer, played: i ? answer : "g1f3", correct: Boolean(i), corrected: !i };
    }) } };
  if (practice) screen.storage.set("tempo.contrast.start." + dataset, JSON.stringify(start));
  const finish = Promise.withResolvers();
  let finishSignal;
  let blocked = false, delayed, starts = 0, reads = 0, scans = 0;
  const basis = () => blocked ? "blocked" : "open";
  const check = practice ? "/api/study/contrast/practice/view" : "/api/openings/consistency/disclosure";
  const gate = Promise.withResolvers();
  const held = [];
  const value = operation === "routes" ? { lines: ["A","B"], targets: [leftTarget,rightTarget] }
    : { available: [], cross_pairs: [] };
  t.mock.method(globalThis, "fetch", (path, options) => {
    if (operation && path.endsWith("/" + operation)) {
      held.push(options.signal);
      if (held.length === 1) return decode ? { ok:true, json: () => gate.promise } : gate.promise;
      return reply(value);
    }
    if (path === "/api/context") return reply({ dataset });
    if (path.startsWith("/api/openings/repertoires")) return reply([other]);
    if (path === "/api/openings/consistency/scan") {
      scans++;
      const pairs = blocked ? [unrelated] : [pair, unrelated];
      return reply({ disclosure_basis: basis(), positions: 4, matches: pairs.length, pairs });
    }
    if (path === "/api/openings/consistency/routes") return reply({ lines: ["A", "B"], targets: [leftTarget, rightTarget] });
    if (path === "/api/study/contrast/practice") { starts++; return reply(graded); }
    if (path === "/api/study/contrast") {
      finishSignal = options.signal;
      return finish.promise;
    }
    if (path === check) {
      reads++;
      if (practice) assert.deepEqual(JSON.parse(options.body), start);
      if (delayed) { delayed.signal = options.signal; return delayed.promise; }
      if (!practice) return reply({ dataset, disclosure_basis: basis() });
      return blocked ? Response.json({ code: "opening_answer_withheld", error: "Withheld" }, { status: 409 }) : reply(graded);
    }
    return reply({ status: "unavailable" });
  });
  await screen.render("Review");
  if (!practice) {
    const option = await screen.until(() => screen.document.querySelector('#repertoire-review-choice option[value="other/white"]'), "repertoire");
    await act(async () => { option.selected = true; option.closest("select").dispatchEvent(new screen.window.Event("change", { bubbles: true })); });
    await screen.click("Scan repertoire");
  }
  const exposed = () => /Bc4/.test(screen.document.body.textContent);
  await screen.until(exposed, "initial answers");
  if (operation) {
    try {
      assert.equal(held.length, 1);
      for (let i = 0; i < 4; i++) {
        await hint();
        await screen.until(exposed, "same basis restores the page");
      }
      assert.equal(held[0].aborted, true);
      assert.equal(held.length, 1, "obsolete physical " + operation + " must retain its slot");
      await act(async () => gate.resolve(decode ? value : reply(value)));
      await screen.until(() => held.length === 2, "one fresh read after settlement");
      assert.equal(held.length, 2);
      assert.ok(exposed());
      await screen.clear();
      assert.equal(channels.size, 0);
    } finally { gate.resolve(decode ? value : reply(value)); }
    return;
  }
  delayed = Promise.withResolvers();
  await hint();
  assert.equal(exposed(), false, "hint immediately hides old answers");
  const old = delayed;
  delayed = null;
  blocked = true;
  await hint();
  assert.ok(old.signal.aborted);
  await act(async () => old.resolve(reply(practice ? graded : { dataset, disclosure_basis: "open" })));
  assert.equal(exposed(), false, "obsolete success cannot reveal a blocked pair");
  if (!practice) assert.match(screen.document.body.textContent, /Qh5/);
  blocked = false;
  // No signal. The next visible check must restore the selected pair.
  for (let i = 0; i < 65 && !exposed(); i++) await act(() => new Promise(resolve => setTimeout(resolve, 100)));
  assert.ok(exposed(), "missed settlement hint");
  assert.equal(starts, Number(practice));
  assert.equal(scans, practice ? 0 : 3);
  await screen.visibility(true);
  assert.equal(exposed(), false);
  const before = reads;
  await hint();
  assert.equal(reads, before);
  blocked = true;
  await screen.visibility(false);
  assert.equal(exposed(), false);
  if (practice) {
    blocked = false;
    await hint();
    await screen.click("Continue");
    blocked = true;
    await hint();
    assert.equal(exposed(), false);
    assert.equal(finishSignal.aborted, false);
    assert.equal(JSON.parse(screen.storage.get("tempo.contrast.profile.practice")).finish, true);
    await act(async () => finish.resolve(reply({ dataset, contrast: null })));
    assert.equal(screen.storage.has("tempo.contrast.profile.practice"), false);
  }
  await screen.clear();
  assert.equal(channels.size, 0);
}

for (const outcome of ["route withheld", "busy once", "busy twice", "permanent"]) test(`Consistency restoration after ${outcome}`, async t => {
  const screen = await mount(t, 'import React from "react"; import { RepertoireConsistency } from "./src/repertoire_consistency.jsx"; import { Notifications } from "./src/notifications.jsx"; export function Review() { return React.createElement(Notifications, null, React.createElement(RepertoireConsistency)); }');
  const channels = new Set();
  const originalChannel = globalThis.BroadcastChannel;
  t.after(() => { globalThis.BroadcastChannel = originalChannel; });
  globalThis.BroadcastChannel = class {
    constructor(name) { if (name === "tempo-opening-disclosure") channels.add(this); }
    close() { channels.delete(this); }
    postMessage() {}
  };
  const hint = () => act(async () => { for (const c of [...channels]) c.onmessage(); });
  const dataset = "profile";
  const address = { basis: { selection: { dataset, repertoire: "other", color: "white" }, replies: 1, lines: 1 }, positions: ["left", "right"] };
  const pair = { address, distance: 1, replies: [{ fen, san: "Bc4" }, { fen: otherFen, san: "Nf3" }] };
  const unrelated = { ...pair, address: { ...address, positions: ["x", "y"] }, replies: [{ fen, san: "Qh5" }, pair.replies[1]] };

  t.mock.timers.enable({ apis: ["Date"] });
  let basis = "initial", scans = 0;
  const optional = Promise.withResolvers();
  const routes = [];
  t.mock.method(globalThis, "fetch", (path, options) => {
    if (path === "/api/context") return reply({ dataset });
    if (path.startsWith("/api/openings/repertoires")) return reply([other]);
    if (path === "/api/openings/consistency/disclosure") return reply({ dataset, disclosure_basis: basis });
    if (path === "/api/openings/consistency/scan") {
      scans++;
      if (basis === "settled" && (scans === 2 || outcome === "busy twice" && scans === 3)) {
        return Response.json({ error: "Briefly occupied" }, { status: outcome === "permanent" ? 409 : 503 });
      }
      const pairs = basis === "initial" && outcome !== "route withheld" ? [unrelated] : [pair, unrelated];
      return reply({ disclosure_basis: basis, positions: 4, matches: pairs.length, pairs });
    }
    if (path === "/api/openings/consistency/routes") {
      const [first] = JSON.parse(options.body).positions;
      routes.push(first);
      if (basis === "protected" && first === "x") return optional.promise;
      if (basis === "protected" && first === "left") {
        return Response.json({ code: "repertoire_reply_withheld", error: "Lead-in withheld" }, { status: 409 });
      }
      return reply({ lines: ["Route " + first, "B"], targets: [leftTarget, rightTarget] });
    }
    return reply({ status: "unavailable" });
  });
  await screen.render("Review");
  const option = await screen.until(() => screen.document.querySelector('#repertoire-review-choice option[value="other/white"]'), "repertoire");
  await act(async () => { option.selected = true; option.closest("select").dispatchEvent(new screen.window.Event("change", { bubbles: true })); });
  await screen.click("Scan repertoire");
  await screen.until(() => screen.button("Qh5 and Nf3"), "unrelated row");
  if (outcome === "route withheld") {
    basis = "protected";
    await hint();
    await screen.until(() => screen.button("Retry saved pair"), "addressed refusal");
    assert.ok(screen.button("Qh5 and Nf3"));
    assert.doesNotMatch(screen.document.body.textContent, /Route left|Saved reply Bc4/);
    assert.deepEqual(routes, ["left", "left"]);
    await screen.click("Qh5 and Nf3");
    assert.ok(screen.button("Keep both replies"), "unrelated actions do not wait for the route");
    await act(async () => optional.resolve(Response.json({}, { status: 503 })));
    assert.ok(screen.button("Keep both replies"));
    assert.ok(screen.button("Retry saved routes"));
    assert.equal(scans, 2);
    await screen.click("Bc4 and Nf3");
    await screen.until(() => screen.button("Retry saved pair"), "withheld again");
    basis = "settled";
    await hint();
    await screen.until(() => screen.document.body.textContent.includes("Route left"), "released route");
  } else {
    basis = "settled";
    await hint();
    assert.match(screen.document.body.textContent, /Briefly occupied/);
    assert.equal(screen.button("Qh5 and Nf3"), undefined);
    await hint();
    assert.equal(scans, 2, "overlapping hints respect backoff");
    t.mock.timers.tick(5000);
    await hint();
    if (outcome === "permanent") {
      assert.equal(scans, 2);
      await screen.click("Scan repertoire");
    } else if (outcome === "busy twice") {
      assert.equal(scans, 3);
      t.mock.timers.tick(5000);
      await hint();
      assert.equal(scans, 3);
      t.mock.timers.tick(5000);
      await hint();
    }
    assert.ok(screen.button("Bc4 and Nf3"));
    assert.doesNotMatch(screen.document.body.textContent, /Briefly occupied/);
  }
  t.mock.timers.tick(30000);
  await hint();
  assert.equal(scans, outcome === "busy twice" ? 4 : 3, "unchanged basis never polls the scan");
});

test("Visible Study card analysis conceals issued answers and restores the same draft without restarting Stockfish", async t => {
  const screen = await mount(t, 'export { CardAnalysis } from "./src/card_analysis.jsx";');
  const channels = new Set();
  const originalChannel = globalThis.BroadcastChannel;
  t.after(() => { globalThis.BroadcastChannel = originalChannel; });
  globalThis.BroadcastChannel = class {
    constructor(name) { if (name === "tempo-opening-disclosure") channels.add(this); }
    close() { channels.delete(this); }
    postMessage() {}
  };
  const hint = () => act(async () => { for (const channel of [...channels]) channel.onmessage(); });
  let poll;
  const arm = globalThis.setTimeout;
  t.mock.method(globalThis, "setTimeout", (callback, delay, ...args) => {
    if (delay === 5000 && callback.name === "poll") { poll = callback; return; }
    return arm(callback, delay, ...args);
  });
  const dataset = "issued";
  const board = new Chess();
  board.move("e4");
  const route = { fen: board.fen(), moves: ["c7c5"] };
  const editor = { kind: "tactic", editable: true, card: "original", version: "issued" };
  const allowed = { dataset, boards: [{ route, editor, color: "black", ply: 0 }] };
  let basis = "open", reads = 0, engines = 0, hold, draft;
  t.mock.method(globalThis, "fetch", async path => {
    const url = new URL(path, "https://tempo.test");
    switch (url.pathname) {
      case "/api/study/card-analysis":
        assert.deepEqual(Object.fromEntries(url.searchParams), { dataset, kind: "tactic", id: "11" });
        reads++;
        if (hold) return hold.promise;
        return reply(basis === "blind" ? { dataset, withheld: true } : allowed);
      case "/api/openings/consistency/disclosure": return reply({ dataset, disclosure_basis: basis });
      case "/api/openings/engine-moves": engines++; break;
      case "/api/openings/pgn": return reply({ main: { fen: route.fen, moves: ["e7e5"] }, variations: [] });
    }
    return reply({ status: "unavailable" });
  });
  await screen.render("CardAnalysis", {
    opened: { ref: { dataset, kind: "tactic", id: 11 } }, sounds: { play() {}, cancel() {} },
    showLichess: true, close() {}, onAuthor: line => { draft = line; },
  });
  const answer = () => [...screen.document.querySelectorAll("button")].find(node => node.textContent.includes("c5"));
  const controls = ["Edit", "Delete", "Analyze on Lichess", "Add analysis line to repertoire"];
  const concealed = () => {
    assert.equal(Boolean(answer()), false, "protected Sicilian reply is absent");
    for (const label of controls) assert.equal(Boolean(screen.button(label)), false, label);
    assert.equal(screen.document.querySelector(".lichess-analysis-link"), null);
  };
  await screen.until(answer, "issued Sicilian reply");
  for (const label of controls) assert.ok(screen.button(label), label);
  hold = Promise.withResolvers();
  await hint();
  concealed();
  const stale = hold;
  hold = null;
  basis = "blind";
  await hint();
  await screen.visibility(true);
  await screen.visibility(false);
  assert.equal(reads, 2, "the superseded read retains its slot until it settles");
  await act(async () => stale.resolve(reply(allowed)));
  concealed();
  assert.match(screen.document.body.textContent, /protected Study answer/);
  basis = "settled";
  await act(async () => poll());
  await screen.until(answer, "released answer after missed hint");
  await screen.click("Paste PGN");
  await screen.paste("1...e5");
  const beforeImport = engines;
  await screen.click("Import PGN branches");
  await screen.until(() => engines > beforeImport, "Stockfish on the draft");
  const previous = engines;
  const count = reads;
  await act(async () => poll());
  assert.equal(reads, count, "stable proof avoids reloading the card");
  basis = "blind";
  await act(async () => poll());
  concealed();
  assert.match(screen.document.body.textContent, /protected Study answer/);
  basis = "unrelated";
  await hint();
  await screen.click("Add analysis line to repertoire");
  assert.deepEqual(draft.moves, ["e7e5"]);
  await act(async () => new Promise(resolve => arm(resolve, 180)));
  assert.equal(engines, previous);
  await screen.visibility(true);
  concealed();
  await screen.visibility(false);
  await screen.until(() => screen.button("Edit"), "freshly authorized editor");
  await screen.clear();
  assert.equal(channels.size, 0);
});

test("mounted reply preview retains its physical delivery after closing the editor", async t => {
  const screen = await mount(t, 'export { EditOpening } from "./src/edit_opening.jsx";');
  const gate = Promise.withResolvers();
  const requests = [];
  t.mock.method(globalThis, "fetch", async (path, request) => {
    if (path === "/api/openings/edit/preview") {
      requests.push(request.signal);
      if (requests.length === 1) await gate.promise;
      return reply({kind:"blind"});
    }
    return reply({status:"unavailable"});
  });
  const line = { dataset:"A", id:"line", repertoire_id:"opening", name:"First line",
    color:"white", start_at:0, revision:1, route:{fen:new Chess().fen(),moves:["e2e4"]} };
  try {
    for (let key = 0; key < 3; key++) {
      await screen.render("EditOpening", {key, line, initialPly:0, initialMovement:"d2d4",
        sounds:{cancel(){},play(){}}});
      await screen.click("Preview reply replacement");
    }
    assert.equal(requests.length, 1, "an unmounted editor still owns the earlier delivery");
    assert.equal(requests[0].aborted, true);
    await act(async () => gate.resolve());
    assert.equal(requests.length, 2, "only the latest edit resumes");
    assert.match(screen.document.body.textContent, /Finish the current Study exercise/);
  } finally { gate.resolve(); }
});

test("a single-entry PGN picker waits for selection and reads the last game of a 100 MiB file", async t => {
  const screen = await mount(t, 'export { PgnPicker } from "./src/pgn_picker.jsx"');
  const chosen = [];
  await screen.render("PgnPicker", { label: "Puzzle PGN", scope: "dataset", onChoose: text => chosen.push(text) });
  const block = new Blob(["x".repeat(1024 * 1024)]);
  const last = '[Event "Last"]\n\n1. d4 d5 *';
  const file = new Blob(["1. e4 {", ...Array(100).fill(block), "} e5 *\n\n", last]);
  const input = screen.document.querySelector('input[type=file]');
  Object.defineProperty(input, "files", {value:[file]});
  await act(async () => input.dispatchEvent(new screen.window.Event("change", { bubbles: true })));
  const number = await screen.until(() => screen.document.querySelector('input[type=number]'), "game number");
  assert.deepEqual(chosen, []);
  await act(async () => {
    number.value = "2";
    number.dispatchEvent(new screen.window.Event("input", { bubbles: true }));
  });
  await screen.click("Use selected game");
  await screen.until(() => chosen.length, "selection");
  assert.deepEqual(chosen, [last]);
});

test("Library bulk draft keeps each starting position when selecting and removing a branch", async t => {
  const { screen, dataset, sounds } = await libraryScreen(t);
  const board = new Chess();
  board.move("e4");
  const routes = [{ fen, moves:["d2d4","d7d5"] }, { fen:board.fen(), moves:["c7c5"] }];
  t.mock.method(globalThis, "fetch", async (path, options) => {
    const { pathname } = new URL(path, "https://tempo.test");
    if (pathname === "/api/context") return reply({ dataset });
    if (pathname === "/api/openings/pgn") {
      if (!JSON.parse(options.body).collection) return Response.json({error:"Previous invalid line"}, {status:400});
      return reply({ routes });
    }
    if (pathname === "/api/openings/consistency/disclosure") return reply({ dataset, disclosure_basis:"open", legacy_drafts_allowed:true });
    return reply([]);
  });
  await screen.render("Library", { beginCreate:true, sounds, learnSide:"black" });
  const control = screen.document.querySelector('.opening-import input[type="file"]');
  Object.defineProperty(control, "files", { configurable:true, value:[new Blob(["invalid *"])] });
  await act(async () => control.dispatchEvent(new screen.window.Event("change", { bubbles:true })));
  await screen.click("Load position");
  assert.match(screen.document.body.textContent, /Previous invalid line/);
  const input = screen.document.querySelector('.opening-import input[type="file"]');
  const file = new Blob(['1. d4 d5 *\n\n[SetUp "1"]\n[FEN "' + board.fen() + '"]\n\n1... c5 *']);
  Object.defineProperty(input, "files", { value:[file] });
  await act(async () => input.dispatchEvent(new screen.window.Event("change", { bubbles:true })));
  await screen.click("Load all games and variations");
  assert.doesNotMatch(screen.document.body.textContent, /Previous invalid line/);
  await screen.click("View alternative 1");
  assert.match(screen.document.body.textContent, /c5/);
  await screen.click("Remove displayed branch from draft");
  assert.match(screen.document.body.textContent, /d5/);
  assert.ok(!screen.button("View alternative 1"));
});

test("Library cannot use a rejected draft's conflict choices on a new collection", async t => {
  const { screen, dataset, sounds, draft } = await libraryScreen(t);
  const entries = new Map();
  t.mock.method(localStorage, "getItem", key => entries.get(key) ?? null);
  t.mock.method(localStorage, "setItem", (key, value) => entries.set(key, value));
  t.mock.method(localStorage, "removeItem", key => entries.delete(key));
  const descriptor = Object.getOwnPropertyDescriptor(navigator, "locks");
  Object.defineProperty(navigator, "locks", { configurable:true, value:{ request: async (_, work) => work() } });
  t.after(() => descriptor ? Object.defineProperty(navigator, "locks", descriptor) : delete navigator.locks);
  let settlement;
  const props = { sounds, fromGame:{...draft, source:"library", name:"Choices", variations:[["d2d4"]]},
    onContinuationDraft() {}, onDiscardContinuation() {},
    onContinuationSaveSettled: (line, result) => { settlement = {...line, ...result}; } };
  t.mock.method(globalThis, "fetch", async path => {
    const { pathname } = new URL(path, "https://tempo.test");
    if (pathname === "/api/context") return reply({dataset});
    if (pathname === "/api/openings/pgn") return reply({routes:[
      {fen, moves:["a2a3"]}, {fen,moves:["b2b3"]},
    ]});
    if (pathname === "/api/openings") return Response.json({
      code:"opening_reply_conflict", error:"Choose a reply",
      replies:{saved:"Nf3", proposed:"d4", branch:1, other_branch:0},
    }, {status:409});
    return reply([]);
  });
  await screen.render("Library", props);
  await act(async () => screen.button("Save opening").closest("form")
    .dispatchEvent(new screen.window.Event("submit", {bubbles:true, cancelable:true})));
  assert.equal(settlement?.accepted, false, screen.document.body.textContent);
  await screen.render("Library", {...props, continuationSettlement:settlement});
  assert.ok(screen.button("Keep Nf3 and remove branch 2 from draft"));
  assert.ok(screen.button("Keep d4 and remove branch 1 from draft"));
  const input = screen.document.querySelector('.opening-import input[type="file"]');
  Object.defineProperty(input, "files", {value:[new Blob(["1. a3 *\n1. b3 *"])]});
  await act(async () => input.dispatchEvent(new screen.window.Event("change", {bubbles:true})));
  await screen.click("Load all games and variations");
  assert.ok(screen.button("View alternative 1"));
  assert.ok(!screen.document.querySelector('[aria-label="Review reply conflict"]'));
});
