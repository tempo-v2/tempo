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

async function mount(t, entry) {
  const { outputFiles: [bundle] } = await build({ absWorkingDir: fileURLToPath(new URL(".", import.meta.url)),
    stdin: { resolveDir: fileURLToPath(new URL(".", import.meta.url)), contents: entry }, bundle: true,
    platform: "node", format: "cjs", external: ["react", "react-dom"], write: false });
  const module = { exports: {} };
  new Function("require", "module", "exports", bundle.text)(createRequire(import.meta.url), module, module.exports);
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
    sessionStorage: { getItem: key => storage.get(key) ?? null, setItem: (key, value) => storage.set(key, value) } };
  const before = Object.fromEntries(Object.keys(globals).map(key => [key, Object.getOwnPropertyDescriptor(globalThis, key)]));
  for (const [key, value] of Object.entries(globals)) Object.defineProperty(globalThis, key, { configurable: true, writable: true, value });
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
    if (path === "/api/openings/consistency/scan") return reply({ positions: 2, matches: 1, pairs: [pair] });
    if (path === "/api/openings/consistency/routes") return reply({ lines: ["1. e4 e5 2. Bc4", "1. e4 c5 2. Nf3"], limited: false });
    if (path === "/api/openings/consistency/reply") return reply({ kind: "saved", target: rightTarget, first_move: "g1f3" });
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
  assert.deepEqual(calls.filter(call => call.path === "/api/openings/consistency/reply").map(call => call.body),
    [{ dataset: "profile", repertoire: "other", color: "white", fen: otherFen }]);
  assert.deepEqual(handoff, { target: { ...rightTarget, dataset: "profile" }, draft: { fen: otherFen, moves: ["g1f3", "b8c6"],
    variations: [["g1f3", "d7d6"]], dataset: "profile", repertoire: "other", color: "white" } });
});

for (const changedProfile of [false, true]) test(`Browse export conceals the saved tape and ${changedProfile ? "rejects a changed profile" : "restores the freshly authorized cursor"}`, async t => {
  const screen = await mount(t, 'export { OpeningBrowser } from "./src/opening_browser.jsx";');
  screen.storage.set("tempo-opening-browser", JSON.stringify({ dataset: "profile", game: ["e2e4", "e7e5"], gamePly: 2, selected: origin }));
  let dataset = "profile";
  let context;
  const requests = [];
  t.mock.method(globalThis, "fetch", (path, request) => {
    const body = request?.body && JSON.parse(request.body);
    if (path === "/api/context") return new Promise(resolve => { context = resolve; });
    if (path === "/api/openings/browse") {
      requests.push(body);
      return reply({ kind: "page", disclosure_basis: "basis", replies_withheld: false,
        books: body.dataset === "profile" ? [{ repertoire: origin, matched: 2, next: [], lines: [{ id: "saved", name: "Saved example", moves: ["e2e4", "e7e5", "g1f3", "b8c6"] }] }] : [] });
    }
    return reply({ status: "unavailable" });
  });
  await screen.render("OpeningBrowser", { sounds: { cancel() {}, play() {} } });
  await screen.until(() => context, "initial context");
  await act(async () => context(reply({ dataset })));
  await screen.click("Saved example");
  assert.ok(screen.button("2… Nc6"));
  assert.equal(screen.document.querySelectorAll("a.lichess-analysis-link").length, 1, "one Lichess handoff for the displayed position");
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
  }
});
