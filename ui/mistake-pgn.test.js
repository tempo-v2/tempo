import assert from "node:assert/strict";
import { test } from "node:test";
import { Chess } from "chess.js";
import { build } from "esbuild";
import { createRequire } from "node:module";
import { parseHTML } from "linkedom";
import { act, createElement } from "react";
import { createRoot } from "react-dom/client";
import { annotateMistakes, mistakeKey, readMistakes, repertoirePgn } from "./src/mistake_pgn.js";

const start = new Chess().fen();
const row = (fen, movement, text = "Watch the fork", shapes = []) => ({ fen, movement, note: { text, shapes } });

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
  assert.equal(output.replace(/ \{\[%tempo_mistake [^}]*\}/g, ""), pgn);
  assert.deepEqual(readMistakes(output), notes);
  assert.deepEqual(readMistakes(annotateMistakes(output, notes)), notes);
  assert.deepEqual(readMistakes(pgn), []);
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
  Object.assign(globalThis, { document, window, IS_REACT_ACT_ENVIRONMENT: true,
    localStorage: { getItem: key => storage.get(key) ?? null, setItem: (key, value) => storage.set(key, value),
      removeItem: key => storage.delete(key) },
  });
  const root = createRoot(document.querySelector("main"));
  t.after(() => act(() => root.unmount()));
  const posts = [];
  const snapshot = { notes: [{ ...row(start, "a2a3", "Old"), revision: 3 }] };
  const previews = [];
  t.mock.method(globalThis, "fetch", async (path, init) => {
    const command = JSON.parse(init.body);
    if (path === "/api/openings/mistake-notes/preview") {
      previews.push(command);
      return Response.json(snapshot);
    }
    assert.equal(path, "/api/openings/mistake-notes");
    posts.push(command);
    if (posts.length === 1) throw new Error("Lost response");
    return Response.json({ request: command.request, saved: 1 });
  });
  const render = visible => act(() => root.render(visible
    ? createElement(RepertoireNotes, { dataset: "test", selected: { id: "book", color: "white" } }) : null));
  await render(true);
  const [annotate, input] = document.querySelectorAll("input");
  const original = "1.e4 {main} (1.d4 d5 {other}) 1...c5 *";
  Object.defineProperty(annotate, "files", { value: [new Blob([original])] });
  let downloaded;
  t.mock.method(URL, "createObjectURL", blob => {
    downloaded = blob;
    return "blob:preview";
  });
  await act(async () => annotate.dispatchEvent(new window.Event("change", { bubbles: true })));
  const annotated = await downloaded.text();
  assert.equal(annotated.replace(/ \{\[%tempo_mistake [^}]*\}/g, ""), original);
  assert.deepEqual(readMistakes(annotated), [row(start, "a2a3", "Old")]);
  assert.equal(previews[0].notes.length, 3);
  assert.ok(previews[0].notes.every(address => Object.keys(address).join() === "fen"));
  assert.equal(storage.size, 0);
  Object.defineProperty(input, "files", { value: [new Blob(["1.e4 {[%tempo_mistake a2a3] New} *"])] });
  await act(async () => input.dispatchEvent(new window.Event("change", { bubbles: true })));
  assert.match(document.body.textContent, /Saved OldImport New/);
  assert.deepEqual(previews[1], { dataset: "test", repertoire: "book", color: "white",
    notes: [{ fen: start, movement: "a2a3" }] });
  assert.equal(posts.length, 0);
  const click = label => act(async () => {
    const button = [...document.querySelectorAll("button")].find(item => item.textContent === label);
    button.click();
  });
  await click("Replace conflicting notes and import");
  assert.equal(posts[0].notes[0].expected, 3);
  assert.equal(storage.size, 1);
  await render(false);
  await render(true);
  await click("Retry note import");
  assert.deepEqual(posts[1], posts[0]);
  assert.equal(storage.size, 0);
  assert.match(document.body.textContent, /Imported 1 notes/);
});
