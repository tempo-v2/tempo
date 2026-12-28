import test from "node:test";
import assert from "node:assert/strict";
import { drawLook } from "./src/practice_look.js";

test("practice draws independently address every pair and allow immediate repeats", () => {
  const pairs = new Set();
  const boards = ["brown", "green", "blue", "walnut", "grey", "plum", "lagoon",
    "terracotta", "maple", "rosewood", "carrara", "jade"];
  const sets = ["cburnett", "merida", "geometric", "staunton", "minimal",
    "arcade", "deco", "bubble", "imperial", "blade"];
  for (const [palette, name] of boards.entries()) {
    for (const [set, pieces] of sets.entries()) {
      const draw = () => {
        const samples = [palette / boards.length, set / sets.length];
        const result = drawLook(() => samples.shift());
        assert.equal(samples.length, 0);
        return result;
      };
      const look = draw();
      assert.equal(look.palette, name);
      assert.equal(look.set, pieces);
      assert.deepEqual(draw(), look);
      pairs.add(JSON.stringify(look));
    }
  }
  assert.equal(pairs.size, 120);
});
