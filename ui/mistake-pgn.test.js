import assert from "node:assert/strict";
import { test } from "node:test";
import { Chess } from "chess.js";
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
