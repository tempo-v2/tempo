import test from "node:test";
import assert from "node:assert/strict";
import { drawLook } from "./src/practice_look.js";

test("practice draws independently address every pair and allow immediate repeats", () => {
  const pairs = new Set();
  for (const palette of [0, 1, 2, 3, 4]) {
    for (const set of [0, 1, 2, 3, 4]) {
      const draw = () => {
        const samples = [palette / 5, set / 5];
        const result = drawLook(() => samples.shift());
        assert.equal(samples.length, 0);
        return result;
      };
      const look = draw();
      assert.equal(look.palette, ["brown", "green", "blue", "walnut", "grey"][palette]);
      assert.equal(look.set, ["cburnett", "merida", "geometric", "staunton", "minimal"][set]);
      assert.deepEqual(draw(), look);
      pairs.add(JSON.stringify(look));
    }
  }
  assert.equal(pairs.size, 25);
});
