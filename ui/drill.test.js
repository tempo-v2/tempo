import assert from "node:assert/strict";
import { createRequire } from "node:module";
import { fileURLToPath } from "node:url";
import { test } from "node:test";
import { build } from "esbuild";
import { parseHTML } from "linkedom";
import { act, createElement } from "react";
import { createRoot } from "react-dom/client";

test("mounted Drill starts by color and only reads choices when its filter opens", async () => {
  const { outputFiles: [bundle] } = await build({
    stdin: { contents: 'export { Drill } from "./src/drill.jsx";',
      resolveDir: fileURLToPath(new URL(".", import.meta.url)) },
    bundle: true, platform: "node", format: "cjs", external: ["react", "react-dom"],
    loader: { ".svg": "dataurl" }, write: false,
  });
  const { document, window } = parseHTML("<html><body><main></main></body></html>");
  window.matchMedia = () => ({ matches: true });
  const calls = [];
  let revision = 0;
  const globals = {
    window, document, HTMLElement: window.HTMLElement, IS_REACT_ACT_ENVIRONMENT: true,
    fetch: async (path, options) => {
      const body = options.body && JSON.parse(options.body);
      calls.push({ path, body });
      if (path.startsWith("/api/openings/repertoires")) {
        return Response.json([
          { id: "italian", color: "white", example_line: "Italian", name_revision: 0 },
          { id: "gambit", color: "white", example_line: "King's Gambit", name_revision: 0 },
        ]);
      }
      return Response.json({ session_id: body.session_id, incarnation: "issued",
        color: "white", revision: revision++, status: "empty", fen: "", legal_moves: [] });
    },
  };
  const previous = Object.fromEntries(Object.keys(globals).map(key => [key, globalThis[key]]));
  Object.assign(globalThis, globals);
  const mod = { exports: {} };
  new Function("module", "exports", "require", bundle.text)(mod, mod.exports, createRequire(import.meta.url));
  const root = createRoot(document.querySelector("main"));
  const click = element => act(async () => {
    assert.ok(element && !element.disabled);
    element.dispatchEvent(new window.Event("click", { bubbles: true }));
  });
  const button = text => [...document.querySelectorAll("button")].find(node => node.textContent.trim() === text);
  try {
    await act(async () => root.render(createElement(mod.exports.Drill, {})));
    assert.ok(button("Black"));
    assert.equal(calls.length, 0);
    await click(button("White"));
    assert.equal(calls.length, 1);
    const start = calls[0].body;
    assert.deepEqual(start, { session_id: start.session_id, color: "white" });
    await click(button("Repertoires"));
    assert.equal(calls[1].path, "/api/openings/repertoires?learner_color=white");
    for (const input of document.querySelectorAll("input")) await click(input);
    await click(button("Apply"));
    assert.deepEqual(calls[2], { path: "/api/drill/filter", body: {
      session_id: start.session_id, incarnation: "issued", revision: 0,
      repertoire_ids: ["italian", "gambit"],
    } });
    await click(button("Repertoires (2)"));
    await click(button("All repertoires"));
    await click(button("Apply"));
    assert.deepEqual(calls[4].body.repertoire_ids, []);
    await click(button("Stop"));
    assert.equal(calls[5].path, "/api/drill/stop");
    assert.equal(calls[5].body.revision, 2);
  } finally {
    await act(async () => root.unmount());
    Object.assign(globalThis, previous);
  }
});
