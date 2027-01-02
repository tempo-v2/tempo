import assert from "node:assert/strict";
import { test } from "node:test";
import { Chess } from "chess.js";
import { build } from "esbuild";
import { createRequire } from "node:module";
import { parseHTML } from "linkedom";
import { act, createElement } from "react";
import { createRoot } from "react-dom/client";
import { annotateMistakes, mistakeKey, pgnPositions, readMistakes, repertoirePgn } from "./src/mistake_pgn.js";

const start = new Chess().fen();
const row = (fen, movement, text = "Watch the fork", shapes = []) => ({ fen, movement, note: { text, shapes } });

test("compact game results remain readable when a repeated note moves", () => {
  const marker = "{[%tempo_mistake d2d4] why [%tempo_end]}";
  for (const result of ["*", "1-0", "0-1", "1/2-1/2"]) {
    const source = "1.e4 *\n\n1.e4" + marker + result;
    const notes = readMistakes(source);
    const output = annotateMistakes(source, notes);
    assert.equal(output, "1.e4 " + marker + " *\n\n1.e4 " + result);
    assert.deepEqual(pgnPositions(output), pgnPositions(source));
    assert.deepEqual(readMistakes(output), notes);
    assert.equal(annotateMistakes(output, notes), output);
    assert.equal(annotateMistakes("1.e4" + marker + result, []), "1.e4 " + result);
  }
  assert.deepEqual(pgnPositions("1.e4*"), [{ fen: start }]);
});

test("moving or combining compact note comments keeps adjacent moves separate", () => {
  const marker = "{[%tempo_mistake d2d4] why [%tempo_end]}";
  const note = row(start, "d2d4", "why");
  for (const source of [
    "1.e4 e5 *\n\n1.e4" + marker + "e5 *",
    "1.e4 e5 *\n\n1.e4" + marker + marker + "e5 *",
    "1.e4 e5 *\n\n1.e4" + marker + "1...e5 *",
    "1.e4 (1.c4" + marker + "e5) e5 *",
    "1.e4 {ordinary}" + marker + "e5 *",
    "1.e4" + marker + "e5 *\r\n\r\n1.e4" + marker + "e5 *",
  ]) {
    const output = annotateMistakes(source, readMistakes(source));
    assert.deepEqual(readMistakes(output), [note]);
    assert.deepEqual(pgnPositions(output), pgnPositions(source));
    assert.equal(annotateMistakes(output, [note]), output);
  }
  assert.equal(annotateMistakes("1.e4" + marker + "e5 *", []), "1.e4 e5 *");
});

test("column-one escape lines survive annotation and never supply moves or notes", () => {
  const note = row(start, "d2d4", "New");
  for (const newline of ["\n", "\r\n", "\r"]) {
    const source = [
      "\uFEFF% exporter metadata [%tempo_mistake d2d4] ignore",
      '[Event "Café"]',
      "% {unclosed ( 1.c4",
      "1.e4 ;ordinary % caption",
      "% 1.d4 *",
      "1...e5 *",
      "% trailing",
    ].join(newline);
    assert.deepEqual(readMistakes(source), []);
    assert.equal(pgnPositions(source).length, 2);
    const edited = annotateMistakes(source, [note]);
    assert.equal(edited, source.replace("caption", "caption [%tempo_mistake d2d4] New [%tempo_end]"));
    assert.deepEqual(readMistakes(edited), [note]);
    assert.equal(annotateMistakes(edited, [note]), edited);
  }
  const plain = "% exporter metadata\n1.e4 {ordinary} *";
  assert.deepEqual(readMistakes(annotateMistakes(plain, [note])), [note]);
  assert.throws(() => readMistakes(" % indented\n1.e4 *"));
});

test("closed notes preserve surrounding directives and prose byte for byte", () => {
  const source = "1.e4 {Main line [%tempo_mistake d2d4] Watch the fork [%cal Rd4e5] [%eval 0.20]} (1.c4) *";
  assert.deepEqual(readMistakes(source), [row(start, "d2d4", "Watch the fork", [["d4", "e5"]])]);
  const closed = source.replace(" [%eval", " [%tempo_end]  text [%eval")
    .replace("0.20]", "0.20]  [%tempo_mistake a2a3] Old [%tempo_end] tail [%csl Gd5]");
  const notes = [row(start, "d2d4", "New"), row(start, "a2a3", "Other")];
  const output = annotateMistakes(closed, notes);
  assert.equal(output, closed.replace("Watch the fork [%cal Rd4e5]", "New").replace("Old", "Other"));
  assert.deepEqual(readMistakes(output), notes);
  assert.equal(annotateMistakes(output, notes), output);
  assert.equal(annotateMistakes(source, notes.slice(0, 1)),
    "1.e4 {Main line [%tempo_mistake d2d4] New [%tempo_end] [%eval 0.20]} (1.c4) *");
});

test("ordinary annotations and nested alternatives survive conditional note transfer", () => {
  const pgn = '[Event "Study"]\n\n1.e4! $1 {main [%cal Gf2f4]} (1.d4 d5 {reply} (1...Nf6 2.c4)) 1...e5 ;keep\n2.Nf3 *';
  const board = new Chess();
  board.move("d4");
  board.move("Nf6");
  const notes = [
    row(start, "a2a3", "  % {[%cal]} \n café \0 ", [["d4", null], ["e2", "e4"], ["e5", null]]),
    row(start, "b2b3", "", [["a1", "h8"]]),
    row(board.fen(), "g1f3"),
  ];
  const output = annotateMistakes(pgn, notes);
  assert.match(output, /\[%tempo_mistake a2a3\].*\[%csl Rd4\] \[%cal Re2e4\] \[%csl Re5\]/);
  assert.equal(output.replace(/ \{\[%tempo_mistake [^}]*\}/g, "").replace(/ \[%tempo_mistake [^}]*/g, ""), pgn);
  assert.deepEqual(readMistakes(output), notes);
  assert.deepEqual(readMistakes(annotateMistakes(output, notes)), notes);
  assert.deepEqual(readMistakes(pgn), []);
});

test("the merged PGN round trips more than 128 addresses", () => {
  const fen = "R6R/3Q2Q1/1Q4Q1/4Q3/2Q4Q/Q4Q2/pp1Q4/kBNNB1K1 w - - 0 1";
  const board = new Chess(fen);
  const source = '[SetUp "1"]\n[FEN "' + fen + '"]\n\n1. Rab8 *';
  const notes = board.moves({ verbose: true }).slice(0, 129).map(move => row(fen, move.lan));
  const first = annotateMistakes(source, notes.slice(0, 128));
  const imported = readMistakes(first);
  assert.deepEqual(imported, notes.slice(0, 128));
  assert.deepEqual(readMistakes(first + "\n\n" + first), imported);
  assert.deepEqual(readMistakes(annotateMistakes(first, [...imported, notes[128]])), notes);
  const extra = annotateMistakes(source, [notes[128]]);
  assert.deepEqual(readMistakes(first + "\n\n" + extra), notes);

  const positions = [];
  const games = [];
  for (const san of ["e4", "d4", "c4", "Nf3", "g3", "b3", "a3"]) {
    const game = new Chess();
    game.move(san);
    positions.push(...game.moves({ verbose: true }).map(move => row(game.fen(), move.lan)));
    games.push("1. " + san + " e5 *");
  }
  const spread = annotateMistakes(games.join("\n\n"), positions.slice(0, 128));
  assert.deepEqual(readMistakes(spread), positions.slice(0, 128));
  assert.deepEqual(readMistakes(annotateMistakes(spread, positions.slice(0, 129))), positions.slice(0, 129));
});

test("large PGNs preserve validated note text and shapes", () => {
  const shapes = Array.from({ length: 32 }, (_, index) => ["a1", index % 2 ? "h8" : null]);
  const note = row(start, "a2a3", "%".repeat(4096), shapes);
  const pgn = annotateMistakes("1.e4 *", [note]);
  assert.deepEqual(readMistakes(pgn), [note]);
  assert.throws(() => annotateMistakes("1.e4 *", [row(start, "a2a3", "Text", [...shapes, ["h8", null]])]));
  const padding = " ".repeat(2 * 1024 * 1024 - pgn.length);
  assert.deepEqual(readMistakes(annotateMistakes(padding + "1.e4 *", [note])), [note]);
  assert.deepEqual(readMistakes(annotateMistakes(padding + " 1.e4 *", [note])), [note]);
});

test("PGN preserves all note text including Unicode boundary whitespace", () => {
  for (const text of [
    "\u00a0", "last\u2028", "last\u00a0", "\u2003\u00a0text\u2029\ufeff",
    "\u0085", "a\u2028b\u2029c", "\r\n\t", "%EMPTY", "literal [%tempo_mistake] {x}",
    "♞🙂e\u0301", "\u2028".repeat(1365), "\0".repeat(4096),
  ]) {
    const note = row(start, "a2a3", text);
    const output = annotateMistakes("1.e4 *", [note]);
    assert.deepEqual(readMistakes(output), [note]);
    const reader = new Chess();
    reader.loadPgn(output);
    assert.deepEqual(readMistakes(reader.pgn()), [note]);
  }
});

test("replace comments after variations without disturbing the intervening source", () => {
  const note = row(start, "d2d4", "new");
  const simple = "1. e4 (1. c4) {[%tempo_mistake d2d4] old} e5 *";
  assert.equal(annotateMistakes(simple, [note]), simple.replace("old", "new [%tempo_end]"));

  const board = new Chess();
  board.move("c4");
  const child = row(board.fen(), "e7e5", "new child");
  const source = "[Event \"Café\"]\r\n\r\n1. e4! {α} (1. c4 d5 (1... Nf6) " +
    "{β [%tempo_mistake e7e5] old child} 2. Nc3) {γ} " +
    "{[%tempo_mistake d2d4] old} 1... e5 *\r\n";
  const expected = source.replace("{α}", "{α [%tempo_mistake d2d4] new [%tempo_end]}")
    .replace("old child", "new child [%tempo_end]").replace("{[%tempo_mistake d2d4] old}", "");
  const output = annotateMistakes(source, [note, child]);
  assert.equal(output, expected);
  assert.deepEqual(readMistakes(output), [note, child]);
  assert.equal(annotateMistakes(output, [note, child]), output);
});

test("an independent PGN reader sees both notes, prose, and the original SAN", () => {
  for (const san of ["e4!", "e4 $1", "e4!? $1 $2"]) {
    const original = "1. " + san + " {A normal comment} 1...e5 2.Nf3 *";
    const notes = [row(start, "a2a3", "First"), row(start, "b2b3", "Second")];
    const output = annotateMistakes(original, notes);
    assert.ok(output.startsWith("1. " + san + " {A normal comment "));
    const reader = new Chess();
    reader.loadPgn(output);
    assert.deepEqual(reader.history(), ["e4", "e5", "Nf3"]);
    assert.match(reader.getComments()[0].comment, /A normal comment .*a2a3.*First.*b2b3.*Second/);
    assert.deepEqual(readMistakes(output), notes);
    assert.equal(annotateMistakes(output, notes), output);
    const bare = annotateMistakes("1. " + san + " *", notes);
    assert.ok(bare.startsWith("1. " + san + " {"));
    reader.loadPgn(bare);
    assert.match(reader.getComments()[0].comment, /a2a3.*First.*b2b3.*Second/);
  }
  const legacy = "1.e4 {Old prose} {[%tempo_mistake a2a3] A} {[%tempo_mistake b2b3] B} *";
  const edited = annotateMistakes(legacy, [row(start, "a2a3", "New"), row(start, "b2b3", "B")]);
  const reader = new Chess();
  reader.loadPgn(edited);
  assert.match(reader.getComments()[0].comment, /Old prose .*a2a3.*New.*b2b3.*B/);
  assert.deepEqual(readMistakes(edited), [row(start, "a2a3", "New"), row(start, "b2b3", "B")]);
});

test("every route, legal promotion and transposed parent survives a multi-game export", () => {
  const fen = "7k/P7/8/8/8/8/8/7K w - - 0 47";
  const lines = [
    { fen: "", moves: ["e2e4", "e7e5", "g1f3"] },
    { fen: "", moves: ["d2d4", "d7d5", "c2c4"] },
    { fen, moves: ["a7a8q"] },
  ];
  const board = new Chess();
  board.move("d4");
  board.move("d5");
  const notes = [row(start, "e2e3"), row(board.fen(), "b1c3"), row(fen, "a7a8n")];
  const output = repertoirePgn(lines, notes);
  assert.equal(output.match(/\[Event /g).length, 3);
  assert.deepEqual(readMistakes(output), notes);
  const transposed = "1.Nf3 Nf6 2.g3 g6 3.Bg2 {[%tempo_mistake d2d4] First} *\n\n1.g3 g6 2.Nf3 Nf6 3.Bg2 {[%tempo_mistake d2d4] First} *";
  assert.equal(readMistakes(transposed).length, 1);
  assert.throws(() => readMistakes(transposed.replace("First", "Second")), /Conflicting/);
  assert.notEqual(mistakeKey(notes[0]), mistakeKey(row(start.replace("KQkq", "-"), "e2e3")));
});

test("reject unanchored, illegal, invalid and oversized notes without partial import", () => {
  for (const invalid of [
    "{[%tempo_mistake a2a3] Text} 1.e4 *",
    "1.e4 {[%tempo_mistake a7a6] Wrong side} *",
    "1.e4 {[%tempo_mistake a2a3] Text [%cal Ra1z8]} *",
    "1.e4 {[%tempo_mistake a2a3] %EMPTY} *",
    "1.e4 {[%tempo_mistake a2a3] " + "é".repeat(2049) + "} *",
    "1.e4 {[%tempo_mistake a2a3] Text [%csl " + "Ra1,".repeat(32) + "Rb2]} *",
    "1.e4 {[%tempo_mistake a2a3] Text} (1.d4",
    " ".repeat(2 * 1024 * 1024 + 1),
  ]) assert.throws(() => readMistakes(invalid));
  const board = new Chess();
  board.move("d4");
  assert.throws(() => annotateMistakes("1.e4 *", [row(board.fen(), "e7e5")]), /matching/);
});

test("mounted transfer previews conflicts, retries the same import and verifies the receipt", async t => {
  const { outputFiles: [bundle] } = await build({
    entryPoints: [new URL("./src/repertoire_notes.jsx", import.meta.url).pathname],
    bundle: true, platform: "node", format: "cjs", external: ["react", "react-dom"], write: false,
  });
  const module = { exports: {} };
  new Function("require", "module", "exports", bundle.text)(createRequire(import.meta.url), module, module.exports);
  const { RepertoireNotes } = module.exports;
  const { document, window } = parseHTML("<html><body><main></main></body></html>");
  const storage = new Map();
  const tabStorage = data => ({
    getItem: key => data.get(key) ?? null,
    setItem: (key, value) => data.set(key, value),
    removeItem: key => data.delete(key),
  });
  Object.assign(globalThis, { document, window, IS_REACT_ACT_ENVIRONMENT: true,
    sessionStorage: tabStorage(storage),
  });
  const root = createRoot(document.querySelector("main"));
  t.after(() => act(() => root.unmount()));
  const listeners = new Set();
  const originalChannel = globalThis.BroadcastChannel;
  globalThis.BroadcastChannel = class {
    constructor() { listeners.add(this); }
    close() { listeners.delete(this); }
  };
  t.after(() => { globalThis.BroadcastChannel = originalChannel; });
  const hint = () => act(async () => { for (const channel of [...listeners]) channel.onmessage?.({}); });
  t.mock.timers.enable({ apis: ["setTimeout"] });
  let blind = false;
  const posts = [];
  const snapshot = { notes: [{ fen: start, movement: "a2a3", note: { shapes: [], text: "Old" }, revision: 3 }] };
  const previews = [];
  let resolveFirst;
  let otherProfile = false;
  const stale = [];
  t.mock.method(globalThis, "fetch", async (path, init) => {
    const command = JSON.parse(init.body);
    if (path === "/api/openings/mistake-notes/preview") {
      previews.push(command);
      if (blind) return Response.json({ code: "opening_answer_withheld" }, { status: 409 });
      return Response.json(snapshot);
    }
    assert.equal(path, "/api/openings/mistake-notes");
    if (otherProfile) {
      stale.push(command);
      return Response.json({ code: "stale_dataset", error: "The Study dataset changed." }, { status: 409 });
    }
    posts.push(command);
    if (posts.length === 1) throw new Error("Lost response");
    if (posts.length === 2) return new Promise(resolve => {
      resolveFirst = () => resolve(Response.json({ request: command.request, saved: 1 }));
    });
    if (posts.length === 3) throw new Error("Lost response in second tab");
    return Response.json({ request: command.request, saved: 1 });
  });
  const render = visible => act(() => root.render(visible
    ? createElement(RepertoireNotes, { dataset: "test", selected: { id: "book", color: "white" } }) : null));
  await render(true);
  const [annotate, input] = document.querySelectorAll("input");
  const original = "1.e4 {main} (1.d4 d5 {other}) 1...c5 *";
  Object.defineProperty(annotate, "files", { configurable: true, value: [new Blob([original])] });
  let downloaded;
  t.mock.method(URL, "createObjectURL", blob => {
    downloaded = blob;
    return "blob:preview";
  });
  await act(async () => annotate.dispatchEvent(new window.Event("change", { bubbles: true })));
  const annotated = await downloaded.text();
  assert.equal(annotated.replace(/ \[%tempo_mistake [^}]*/g, ""), original);
  assert.deepEqual(readMistakes(annotated), [row(start, "a2a3", "Old")]);
  assert.equal(previews[0].notes.length, 3);
  assert.ok(previews[0].notes.every(address => Object.keys(address).join() === "fen"));
  assert.equal(storage.size, 0);
  Object.defineProperty(input, "files", { configurable: true, value: [downloaded] });
  await act(async () => input.dispatchEvent(new window.Event("change", { bubbles: true })));
  assert.match(document.body.textContent, /All imported notes already match/);
  Object.defineProperty(annotate, "files", { value: [downloaded] });
  await act(async () => annotate.dispatchEvent(new window.Event("change", { bubbles: true })));
  assert.equal(await downloaded.text(), annotated);
  assert.doesNotMatch(document.body.textContent, /Replace notes and download/);
  Object.defineProperty(input, "files", { value: [new Blob(["1.e4 {[%tempo_mistake a2a3] New} *"])] });
  await act(async () => input.dispatchEvent(new window.Event("change", { bubbles: true })));
  assert.match(document.body.textContent, /Saved OldImport New/);
  assert.deepEqual(previews[3], { dataset: "test", repertoire: "book", color: "white",
    notes: [{ fen: start, movement: "a2a3" }] });
  assert.equal(posts.length, 0);
  const click = label => act(async () => {
    const button = [...document.querySelectorAll("button")].find(item => item.textContent === label);
    button.click();
  });
  const current = downloaded;
  Object.defineProperty(annotate, "files", { value: [new Blob(["1.e4 {[%tempo_mistake a2a3] New} *"])] });
  await act(async () => annotate.dispatchEvent(new window.Event("change", { bubbles: true })));
  assert.equal(downloaded, current);
  assert.match(document.body.textContent, /PGN NewSaved Old/);
  const annotation = () => act(async () => annotate.dispatchEvent(new window.Event("change", { bubbles: true })));
  const importFile = () => act(async () => input.dispatchEvent(new window.Event("change", { bubbles: true })));
  blind = true;
  await hint();
  assert.doesNotMatch(document.body.textContent, /Saved Old|Replace notes and download|Replace conflicting notes and import/,
    "peer issuance must withdraw retained PGN and saved notes");
  assert.equal(downloaded, current);
  assert.equal(posts.length, 0);
  blind = false;
  await annotation();
  assert.match(document.body.textContent, /PGN NewSaved Old/);
  blind = true;
  await act(async () => { t.mock.timers.tick(5000); });
  assert.doesNotMatch(document.body.textContent, /Saved Old|Replace notes and download/, "a missed hint cannot authorize the download");
  blind = false;
  await importFile();
  assert.match(document.body.textContent, /Saved OldImport New/);
  blind = true;
  await hint();
  assert.doesNotMatch(document.body.textContent, /Saved Old|Replace conflicting notes and import/);
  blind = false;
  await annotation();
  blind = true;
  await click("Replace notes and download");
  assert.equal(downloaded, current, "confirming a cached annotation requires current permission");
  blind = false;
  await annotation();
  await click("Replace notes and download");
  assert.deepEqual(readMistakes(await downloaded.text()), [row(start, "a2a3", "Old")]);
  assert.equal(storage.size, 0);
  await act(async () => input.dispatchEvent(new window.Event("change", { bubbles: true })));
  await click("Replace conflicting notes and import");
  assert.equal(posts[0].notes[0].expected, 3);
  assert.equal(storage.size, 1);
  await render(false);
  await render(true);
  otherProfile = true;
  await click("Retry note import");
  assert.deepEqual(stale[0], posts[0]);
  assert.equal(storage.size, 1);
  otherProfile = false;
  await click("Retry note import");
  assert.deepEqual(posts[1], posts[0]);
  await hint();
  assert.equal(storage.size, 1);
  assert.equal(posts.length, 2);
  const otherStorage = new Map();
  globalThis.sessionStorage = tabStorage(otherStorage);
  const otherContainer = document.createElement("main");
  const other = createRoot(otherContainer);
  t.after(() => act(() => other.unmount()));
  await act(() => other.render(createElement(RepertoireNotes, { dataset: "test", selected: { id: "book", color: "white" } })));
  const otherInput = otherContainer.querySelectorAll("input")[1];
  Object.defineProperty(otherInput, "files", { value: [new Blob(["1.e4 {[%tempo_mistake a2a3] Other} *"])] });
  await act(async () => otherInput.dispatchEvent(new window.Event("change", { bubbles: true })));
  await act(async () => otherContainer.querySelectorAll("button")[1].click());
  assert.notEqual(posts[2].request, posts[0].request);
  assert.equal(otherStorage.size, 1);
  await act(async () => resolveFirst());
  assert.equal(storage.size, 0);
  assert.equal(otherStorage.size, 1);
  assert.match(document.body.textContent, /Imported 1 notes/);
  otherProfile = true;
  await act(async () => otherContainer.querySelector("button").click());
  assert.deepEqual(stale[1], posts[2]);
  assert.equal(otherStorage.size, 1);
  otherProfile = false;
  await act(async () => otherContainer.querySelector("button").click());
  assert.deepEqual(posts[3], posts[2]);
  assert.equal(otherStorage.size, 0);
});
