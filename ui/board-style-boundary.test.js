import test from "node:test";
import assert from "node:assert/strict";
import { readFile } from "node:fs/promises";
import { build } from "esbuild";

// Tempo may style the public Board root and its documented custom properties.
// Its stylesheet must not depend on Board's renderer-owned descendant markup.
test("mounted board styling stays inside the Board owner", async () => {
  const applicationCss = await readFile(new URL("./src/style.css", import.meta.url), "utf8");
  const applicationRules = applicationCss.replace(/\/\*[\s\S]*?\*\//g, "");
  const selectors = [...applicationRules.matchAll(/([^{}]+)\{/g)]
    .flatMap(match => match[1].split(",")).map(selector => selector.trim());
  for (const selector of selectors) {
    assert.doesNotMatch(selector,
      /\.cg-[\w-]+|\b(?:cg-board|cg-container|cg-helper|cg-auto-pieces)\b|\.tempo-board-[\w-]+|\.tempo-(?:coordinates|theme|pieces)-[\w-]+|(?:^|[\s>+~,(])coords?(?=$|[\s.#:[>+~,)])/,
      `application selector must not access Board renderer internals: ${selector}`);
    // The application may style the Board root itself, including simple
    // interaction states, but may not select any descendant of that root.
    const root = /\.(?:tempo-board|board-display)(?![\w-])/.exec(selector);
    if (root) {
      const tail = selector.slice(root.index + root[0].length);
      assert.match(tail, /^(?::(?:focus|focus-visible|hover|active|disabled))*$/,
        `application selector must stop at the Board root: ${selector}`);
    }
  }

  const { outputFiles: [css] } = await build({
    stdin: { contents: '@import "@tempo-v2/core-components/styles.css";', resolveDir: new URL(".", import.meta.url).pathname, loader: "css" },
    bundle: true, write: false, loader: { ".svg": "dataurl" },
  });
  assert.match(css.text, /\.tempo-board \.tempo-coordinates-inset coords/,
    "the consumed Core stylesheet owns edge-coordinate styling");
});

test("packaged boards own separate arrow filters across orientations and layers", async () => {
  const [{ parseHTML }, React, { createRoot }, { Board }, { installBoardGeometry }] = await Promise.all([
    import("linkedom"), import("react"), import("react-dom/client"), import("@tempo-v2/core-components"), import("./board-fixture.js"),
  ]);
  const { window, document } = parseHTML("<html><body><main></main></body></html>");
  const restoreGeometry = installBoardGeometry(window);
  window.matchMedia = () => ({ matches: true });
  const globals = { window, document, IS_REACT_ACT_ENVIRONMENT: true,
    requestAnimationFrame: cb => setTimeout(cb, 0), cancelAnimationFrame: clearTimeout };
  const previous = Object.fromEntries(Object.keys(globals).map(key => [key, Object.getOwnPropertyDescriptor(globalThis, key)]));
  for (const [key, value] of Object.entries(globals)) Object.defineProperty(globalThis, key, { configurable: true, writable: true, value });
  const root = createRoot(document.querySelector("main"));
  const boardRef = React.createRef();
  const render = (orientation, destination = "h8") => React.act(async () => {
    const props = { fen: "start", turn: "white", check: false, mode: "legal", positionIdentity: "test", positionRevision: 0,
      shapes: [{ orig: "a1", dest: destination, brush: "green" },
        { orig: "b2", dest: "b4", brush: "blue", below: true }] };
    root.render(React.createElement("div", null,
      React.createElement(Board, { ...props, orientation, ref: boardRef }),
      React.createElement(Board, { ...props, orientation: "black", shapes: [
        { orig: "c1", dest: "f4", brush: "green" },
        { orig: "a2", dest: "a4", brush: "blue", below: true }] })));
    await new Promise(resolve => setTimeout(resolve, 20));
  });
  try {
    await render("white");
    await React.act(() => new Promise(resolve => setTimeout(resolve, 40)));
    const boards = () => [...document.querySelectorAll(".tempo-board")];
    const filter = (board, layer) => board.querySelector(`${layer} line`)?.getAttribute("filter");
    const above = filter(boards()[0], ".cg-shapes");
    const below = filter(boards()[1], ".cg-shapes-below");
    for (const [layer, suffix] of [[".cg-shapes", "above"], [".cg-shapes-below", "below"]]) {
      const references = boards().map(board => filter(board, layer));
      assert.notEqual(references[0], references[1], `${suffix} filter IDs differ across boards`);
      for (const [index, reference] of references.entries()) {
        assert.match(reference ?? "", new RegExp(`^url\\(#tempo-arrow-outline-\\d+-${suffix}\\)$`));
        const id = reference.slice(5, -1);
        const local = boards()[index].querySelector(`[id="${id}"]`);
        assert.ok(local, `board ${index} owns its ${suffix} definition`);
        assert.ok(document.getElementById(id) === local, `board ${index} resolves its own ${suffix} definition`);
      }
    }
    const line = boards()[0].querySelector(".cg-shapes line");
    let redundantWrites = 0;
    const originalSet = line.setAttribute.bind(line);
    line.setAttribute = (name, value) => {
      if (name === "filter") redundantWrites++;
      return originalSet(name, value);
    };
    await React.act(async () => { boardRef.current.selectSquare("e2"); await new Promise(resolve => setTimeout(resolve, 40)); });
    assert.equal(redundantWrites, 0, "unchanged SVG redraw does not rewrite arrow filters");
    await render("white", "g7");
    await React.act(() => new Promise(resolve => setTimeout(resolve, 40)));
    assert.equal(filter(boards()[0], ".cg-shapes"), above, "a changed arrow receives the outline filter");
    await render("black");
    await React.act(() => new Promise(resolve => setTimeout(resolve, 40)));
    assert.equal(filter(boards()[0], ".cg-shapes"), above, "flipping keeps the filter connected");
    assert.ok(document.getElementById(above.slice(5, -1)), "the flipped board owns its filter");
    assert.equal(filter(boards()[1], ".cg-shapes-below"), below, "another board remains independent");
  } finally {
    await React.act(async () => root.unmount());
    restoreGeometry();
    for (const [key, descriptor] of Object.entries(previous)) {
      if (descriptor) Object.defineProperty(globalThis, key, descriptor);
      else delete globalThis[key];
    }
  }
});
