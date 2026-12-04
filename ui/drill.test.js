import assert from "node:assert/strict";
import { createRequire } from "node:module";
import { fileURLToPath } from "node:url";
import { test } from "node:test";
import { build } from "esbuild";
import { parseHTML } from "linkedom";
import { act, createElement } from "react";
import { createRoot } from "react-dom/client";

async function withDrill({ repertoirePage, filterReply }, exercise) {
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
        const query = new URL(path, "https://localhost").searchParams;
        return Response.json(repertoirePage(query.get("after")));
      }
      const rejection = path === "/api/drill/filter" && await filterReply(body);
      if (rejection) return rejection;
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
    await exercise({ document, calls, click, button });
  } finally {
    await act(async () => root.unmount());
    Object.assign(globalThis, previous);
  }
}

const choice = (id, example_line = id) => ({ id, color: "white", example_line, name_revision: 0 });

test("mounted Drill loads choices on open and only reopens the confirmed filter", async () => {
  const firstApply = Promise.withResolvers();
  await withDrill({
    repertoirePage: () => [choice("italian", "Italian"), choice("gambit", "King's Gambit")],
    filterReply: body => body.repertoire_ids.length ? firstApply.promise : undefined,
  }, async ({ document, calls, click, button }) => {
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
    assert.equal(button("Repertoires").disabled, true);
    assert.equal(document.querySelector("fieldset").hasAttribute("disabled"), true);
    await act(async () => firstApply.resolve());
    await click(button("Repertoires (2)"));
    assert.ok([...document.querySelectorAll("input")].every(input => input.checked));
    await click(button("All repertoires"));
    await click(button("Apply"));
    assert.deepEqual(calls[4].body.repertoire_ids, []);
    await click(button("Stop"));
    assert.equal(calls[5].path, "/api/drill/stop");
    assert.equal(calls[5].body.revision, 2);
  });
});

test("mounted Drill edits oversized filters and replays only uncertain deliveries", async () => {
  const rows = Array.from({ length: 260 }, (_, index) =>
    choice(`${String(index).padStart(3, "0")}-${"é".repeat(125)}`, `Repertoire ${index + 1}`));
  let deliveries = 0;
  await withDrill({
    repertoirePage: after => {
      const start = after ? rows.findIndex(row => row.id === after) + 1 : 0;
      return rows.slice(start, start + 50);
    },
    filterReply: () => {
      deliveries += 1;
      if (deliveries === 1) return new Response(null, { status: 413 });
      if (deliveries === 2) throw new Error("Delivery interrupted");
    },
  }, async ({ document, calls, click, button }) => {
    await click(button("White"));
    await click(button("Repertoires"));
    for (let start = 0; start < rows.length; start += 50) {
      if (start > 0) await click(button("Load more repertoires"));
      const inputs = [...document.querySelectorAll("input")].slice(start);
      for (const input of inputs) await click(input);
    }
    const filterCalls = () => calls.filter(call => call.path === "/api/drill/filter");
    assert.equal(button("Apply").disabled, true);
    assert.match(document.querySelector('[role="alert"]').textContent, /Select fewer repertoires/);
    assert.equal(filterCalls().length, 0);

    await click(button("All repertoires"));
    const [first, second] = document.querySelectorAll("input");
    await click(first);
    await click(second);
    await click(button("Apply"));
    assert.equal(button("Apply").disabled, true);
    assert.equal(button("Retry"), undefined);
    assert.equal(button("Repertoires").getAttribute("aria-expanded"), "true");
    assert.equal(button("Try again").disabled, false);
    await click(second);
    await click(button("Apply"));
    assert.equal(button("Apply").disabled, true);
    await click(second);
    await click(button("Retry"));
    const [rejected, interrupted, retry] = filterCalls();
    assert.deepEqual(rejected.body.repertoire_ids, [rows[0].id, rows[1].id]);
    assert.deepEqual(interrupted.body.repertoire_ids, [rows[0].id]);
    assert.deepEqual(retry, interrupted);
    assert.equal(rejected.body.revision, retry.body.revision);
    assert.equal(button("Repertoires (1)").getAttribute("aria-expanded"), "false");
  });
});

test("mounted Drill recovers an expired filter command with the last confirmed selection", async () => {
  await withDrill({
    repertoirePage: () => [choice("italian"), choice("gambit")],
    filterReply: body => body.repertoire_ids.includes("gambit")
      ? Response.json({ code: "drill_session_expired", error: "Session expired" }, { status: 409 })
      : undefined,
  }, async ({ document, calls, click, button }) => {
    await click(button("White"));
    await click(button("Repertoires"));
    await click(document.querySelectorAll("input")[0]);
    await click(button("Apply"));
    await click(button("Repertoires (1)"));
    const [italian, gambit] = document.querySelectorAll("input");
    await click(italian);
    await click(gambit);
    await click(button("Apply"));
    await click(button("Retry"));

    const commands = calls.filter(call => call.path.startsWith("/api/drill/"));
    assert.deepEqual(commands.map(call => call.path), [
      "/api/drill/start", "/api/drill/filter", "/api/drill/filter", "/api/drill/start",
    ]);
    assert.deepEqual(commands[1].body.repertoire_ids, ["italian"]);
    assert.deepEqual(commands[2].body.repertoire_ids, ["gambit"]);
    assert.deepEqual(commands[3].body.repertoire_ids, ["italian"]);
    assert.notEqual(commands[3].body.session_id, commands[0].body.session_id);
    await click(button("Repertoires (1)"));
    assert.deepEqual([...document.querySelectorAll("input")].map(input => input.checked), [true, false]);
  });
});
