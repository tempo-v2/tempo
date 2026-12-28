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

test("overlapping first tabs share a seed and storage events cannot reroll a mounted look", async t => {
  const { parseHTML } = await import("linkedom");
  const { act, createElement } = await import("react");
  const { createRoot } = await import("react-dom/client");
  const { window, document } = parseHTML("<html><body><main></main></body></html>");
  const saved = new Map();
  const queue = [];
  const globals = { window, document, IS_REACT_ACT_ENVIRONMENT: true,
    localStorage: { getItem: key => saved.get(key), setItem: (key, value) => saved.set(key, value) } };
  const previous = Object.fromEntries(Object.keys(globals).map(key => [key, globalThis[key]]));
  Object.assign(globalThis, globals);
  const locks = { request(name, options, run) {
    return new Promise(resolve => queue.push(() => resolve(run())));
  } };
  const navigator = globalThis.navigator;
  const original = Object.getOwnPropertyDescriptor(navigator, "locks");
  Object.defineProperty(navigator, "locks", { configurable: true, value: locks });
  const root = createRoot(document.querySelector("main"));
  t.after(async () => {
    await act(async () => root.unmount());
    if (original) Object.defineProperty(navigator, "locks", original);
    else delete navigator.locks;
    Object.assign(globalThis, previous);
  });
  const tabs = await Promise.all(["a", "b"].map(tab => import("./src/practice_look.js?" + tab)));
  function Board({ tab }) {
    const look = tab.usePracticeLook(["study", "retained"]);
    return createElement("span", null, JSON.stringify(look));
  }
  await act(async () => root.render(tabs.map((tab, key) => createElement(Board, { key, tab }))));
  assert.equal(queue.length, 2);
  assert.equal(saved.size, 0);
  await act(async () => queue.forEach(run => run()));
  const looks = () => [...document.querySelectorAll("span")].map(node => node.textContent);
  const initial = looks();
  assert.ok(JSON.parse(initial[0]).palette);
  assert.equal(initial[0], initial[1]);
  assert.equal(saved.size, 1);
  const [key] = saved.keys();
  saved.set(key, "f".repeat(32));
  await act(async () => window.dispatchEvent(Object.assign(new window.Event("storage"), { key })));
  assert.deepEqual(looks(), initial);
});
