import test from "node:test";
import assert from "node:assert/strict";
import { gameRanges, pgnBatches, moveText } from "./src/pgn_records.js";
import { collectionWindow } from "./src/game-upload-journal.js";
import { createHash } from "node:crypto";

test("entry boundaries ignore tags, nested variations and comments, even across reads", async () => {
  const a = '[Event "one ] \\" *"]\n\n1. e4 {1-0 [x]} (1. d4 (1. c4)) e5 *\n\n';
  const b = '[Event "two"]\n\n1. d4 ; *\nd5 1/2-1/2\n';
  const blob = new Blob([a, b, "1. c4 *"]);
  for (const n of [1, 5, 1024]) {
    const games = await Array.fromAsync(gameRanges(blob, undefined, undefined, n));
    assert.deepEqual(await Promise.all(games.map(g => blob.slice(g.start, g.end).text())), [a,b,"1. c4 *"]);
  }
  await assert.rejects(Array.fromAsync(gameRanges(new Blob(["1. e4 {unfinished"]))), /Incomplete/);
});

test("100 MiB and larger collections preserve every byte and the final game", async () => {
  const game = '[White "Test"]\n[Black "Example"]\n\n1. e4 e5 2. Nf3 Nc6 3. Bc4 Bc5 4. c3 Nf6 5. d4 exd4 *\n\n';
  const block = new Blob([game.repeat(10000)]);
  for (const size of [100*1024*1024,101*1024*1024]) {
    const count = Math.floor((size - 64)/block.size);
    const last = '[Event "Final"]\n\n1. d4 d5 *';
    const file = new Blob([...Array(count).fill(block), " ".repeat(size - block.size*count - last.length),last]);
    assert.equal(file.size, size);
    const hash = createHash("sha256"), original = createHash("sha256");
    for await (const bytes of file.stream()) original.update(bytes);
    let seen = 0, cursor = 0, tail;
    for await (const {start, end} of pgnBatches(file)) {
      assert.equal(start, cursor);
      const slice = file.slice(start,end);
      const text = await slice.text();
      seen += text.split("*").length - 1;
      hash.update(text);
      cursor = end;
      tail = text;
    }
    assert.equal(cursor,size);
    assert.equal(seen,count*10000+1);
    assert.ok(tail.endsWith(last));
    assert.equal(hash.digest("hex"), original.digest("hex"));
  }
});

test("single-entry move editor reads past a large inline annotation", async () => {
  const comment = new Blob(["x".repeat(1024*1024)]);
  const file = new Blob(["1. e4 {", ...Array(100).fill(comment), "} e5 (1... c5) *"]);
  const expected = "1. e4   e5 (1... c5) *";
  assert.equal(await moveText(file),expected);
  const windows = await Array.fromAsync(pgnBatches(file));
  assert.equal((await collectionWindow({source:file,windows,index:0})).pgn,expected);
});
