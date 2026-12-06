import assert from "node:assert/strict";
import { readFile } from "node:fs/promises";
import { createRequire } from "node:module";
import { test } from "node:test";
import { fileURLToPath } from "node:url";
import { build } from "esbuild";
import { Chess } from "chess.js";
import { parseHTML } from "linkedom";
import { act, createElement } from "react";
import { createRoot } from "react-dom/client";

const scopePath = "/api/study/opening-focus";
const journalKey = "tempo.opening-focus:original";
const repertoire = { id: "italian", color: "white", example_line: "Italian", name_revision: 1 };
const firstDay = "2026-12-01";
const laterDay = "2026-12-02";

test("mounted Opening study settles the original start before starting a different selection", async t => {
  const dir = fileURLToPath(new URL("./src", import.meta.url));
  const source = await readFile(new URL("./src/main.jsx", import.meta.url), "utf8");
  const { outputFiles: [bundle] } = await build({
    absWorkingDir: dir,
    stdin: { contents: source.slice(0, source.indexOf('\nconst root = document.getElementById("root")')) +
      "\nexport { App, Notifications };", resolveDir: dir, loader: "jsx" },
    bundle: true, platform: "node", format: "cjs", external: ["react", "react-dom"],
    loader: { ".css": "empty" }, write: false,
  });
  for (const scenario of [
    { label: "accepted start with a lost reply and an unavailable Study status", accepted: true,
      failStatus: true, names: ["First line", "Second line"] },
    { label: "accepted start with renamed display labels", accepted: true, names: ["Former line title", "Renamed line"] },
    { label: "accepted start with an absent display label", accepted: true, names: ["First line", undefined] },
    { label: "an uncertain replay leaves the original command in the journal", accepted: true,
      uncertain: true, names: ["First line", "Second line"] },
    { label: "a withdrawn line that never accepted the original start", names: ["First line", "Second line"] },
    { label: "superseded Study day and revision", rollDay: true, names: ["Line A", "Line B"] },
    { label: "profile replacement and scoped Recall recovery", replace: true, names: ["Old profile line", "New profile line"] },
    { label: "navigation during recovery prevents a fresh start", leave: true, names: ["Line A", "Line B"] },
  ]) {
    await t.test(scenario.label, async t => {
      const { window, document } = parseHTML("<html><body><div id='root'></div></body></html>");
      window.matchMedia = () => ({ matches: true });
      const session = new Map();
      const storage = values => ({
        getItem: key => values.get(key) ?? null,
        setItem: (key, value) => values.set(key, value),
        removeItem: key => values.delete(key),
      });
      const globals = {
        window, document, HTMLElement: window.HTMLElement, IS_REACT_ACT_ENVIRONMENT: true,
        requestAnimationFrame: callback => setTimeout(callback, 0), cancelAnimationFrame: clearTimeout,
        getComputedStyle: () => ({ getPropertyValue: () => "" }),
        ResizeObserver: class { observe() {} disconnect() {} },
        sessionStorage: storage(session), localStorage: storage(new Map([["tempo-v2-board-sounds", "false"]])),
      };
      const previous = Object.fromEntries(Object.keys(globals).map(key => [key, Object.getOwnPropertyDescriptor(globalThis, key)]));
      for (const [key, value] of Object.entries(globals)) {
        Object.defineProperty(globalThis, key, { configurable: true, writable: true, value });
      }

      let dataset = "original";
      let day = firstDay;
      let revision = 0;
      let focus = null;
      let withdrawn = false;
      let oldDeliveries = 0;
      let recallDeliveries = 0;
      let failFocusStatus = false;
      const recovery = Promise.withResolvers();
      let replayHeld = false;
      const trace = [];
      const scopeEffects = [];
      const additions = [];
      const drills = [];
      const stops = [];
      const unexpected = [];
      const route = { fen: new Chess().fen(), moves: ["e2e4", "e7e5", "g1f3"] };
      const stale = () => Response.json({ code: "stale_dataset", error: "The Study dataset changed." }, { status: 409 });
      const accept = intent => {
        revision += 1;
        const { repertoire, color, line } = intent;
        focus = { request: intent.request, dataset, day, scope: { repertoire, color, line }, remaining_slots: 0, paused: false };
        scopeEffects.push({ line, dataset, day });
      };

      t.mock.method(globalThis, "fetch", async (path, options) => {
        const url = new URL(path, "http://tempo.test");
        switch (url.pathname) {
          case "/api/context": return Response.json({ dataset });
          case "/api/settings/opening-playback": return Response.json({ delay_ms: 100 });
          case "/api/study": return Response.json(null);
          case "/api/study/counts": return Response.json({ dataset, day, reviews: 0, new: 0, preparing: false });
          case "/api/study/next": return Response.json(null);
          case "/api/openings/browse": return Response.json({ kind: "page", books: [] });
          case "/api/openings/repertoires": return Response.json([repertoire]);
          case "/api/openings/repertoires/italian/white/lines":
            return Response.json((withdrawn ? ["second"] : ["first"]).map(id => ({
              dataset, id, repertoire_id: repertoire.id, color: repertoire.color, route, start_at: 0,
              name: scenario.names[id === "first" ? 0 : 1],
            })));
          case scopePath: {
            if (options.method !== "POST") {
              trace.push({ revision, day });
              return failFocusStatus
                ? Response.json({ code: "view_unavailable" }, { status: 503 })
                : Response.json({ revision, day, focus });
            }
            const intent = JSON.parse(options.body);
            if (intent.action === "stop") {
              assert.equal(intent.dataset, dataset);
              assert.equal(intent.request, focus?.request);
              stops.push(intent);
              focus = null;
              revision += 1;
              return Response.json({ request: intent.request, active: false });
            }
            trace.push(intent);
            assert.equal(session.get("tempo.opening-focus:" + intent.dataset), options.body, "send the journaled command");
            if (intent.dataset !== dataset) return stale();
            if (intent.line === "first") {
              oldDeliveries += 1;
              if (oldDeliveries === 1) {
                if (scenario.accepted) accept(intent);
                throw new TypeError("Start reply lost");
              }
              if (scenario.uncertain && oldDeliveries === 2) return Response.json({ active: true, request: "unrelated" });
              if (scenario.leave) {
                replayHeld = true;
                await recovery.promise;
              }
              if (focus?.request === intent.request) return Response.json({ request: intent.request, active: true });
            }
            if (intent.day !== day || intent.expected !== revision) {
              return Response.json({ request: intent.request, active: false });
            }
            if (intent.line === "first" && withdrawn) {
              return Response.json({ error: "This opening is no longer available" }, { status: 400 });
            }
            accept(intent);
            failFocusStatus = Boolean(scenario.failStatus);
            return Response.json({ request: intent.request, active: true });
          }
          case scopePath + "/availability": return scenario.failStatus
            ? Response.json({ code: "view_unavailable" }, { status: 503 })
            : Response.json({ request: focus?.request, unseen: true });
          case "/api/study/add-new": {
            const intent = JSON.parse(options.body);
            assert.equal(intent.opening_focus, focus.request);
            additions.push(intent);
            focus = { ...focus, remaining_slots: 1 };
            return Response.json({ status: "added", added: 1 });
          }
          case "/api/drill/start": {
            const intent = JSON.parse(options.body);
            drills.push(intent);
            if (intent.dataset !== dataset) return stale();
            recallDeliveries += 1;
            return Response.json({ session_id: intent.session_id, incarnation: "issued", color: "white",
              revision: 0, status: "empty", fen: "", legal_moves: [] });
          }
          case "/api/drill/restart":
            return Response.json({ code: "drill_session_expired", error: "Session expired." }, { status: 409 });
          case "/api/drill/stop": return Response.json(null);
          default:
            unexpected.push(path);
            return Response.json({ error: "Unexpected request" }, { status: 404 });
        }
      });

      const button = name => [...document.querySelectorAll("button")].find(element =>
        element.textContent.trim() === name || element.getAttribute("aria-label") === name);
      const click = name => act(async () => {
        const target = button(name);
        assert.ok(target && !target.disabled, name);
        target.click();
      });
      const until = async (predicate, label) => {
        for (let tick = 0; tick < 70 && !predicate(); tick += 1) {
          await act(() => new Promise(resolve => setTimeout(resolve, 10)));
        }
        assert.ok(predicate(), label);
      };
      async function chooseLine(name) {
        await click("Openings");
        await click("Library");
        const browse = "Browse moves in Italian (white)";
        await until(() => button(browse), "repertoire choices are available");
        await click(browse);
        const study = "Study line " + name;
        await until(() => button(study), "selected saved line is available");
        if (withdrawn) assert.equal(button("Study line " + scenario.names[0]), undefined, "the old line was withdrawn");
        await click(study);
      }
      const module = { exports: {} };
      new Function("require", "module", "exports", bundle.text)(createRequire(import.meta.url), module, module.exports);
      const { App, Notifications } = module.exports;
      const root = createRoot(document.querySelector("#root"));
      try {
        await act(async () => root.render(createElement(Notifications, null, createElement(App, {}))));
        await chooseLine(scenario.names[0]);
        trace.length = 0;
        await click("Learn new moves");
        assert.match(document.querySelector("[role=alert]").textContent, /Start reply lost/);
        const original = JSON.parse(session.get(journalKey));
        assert.deepEqual(trace, [{ revision: 0, day: firstDay }, original]);
        assert.deepEqual(original, { action: "start", request: original.request, dataset: "original",
          repertoire: "italian", color: "white", line: "first", expected: 0, day: firstDay });
        withdrawn = true;
        if (scenario.rollDay) {
          day = laterDay;
          revision = 14;
        }
        await chooseLine(scenario.names[1]);
        trace.length = 0;
        if (scenario.replace) dataset = "replacement";
        await click("Learn new moves");

        if (scenario.replace) {
          assert.deepEqual(trace, [original]);
          assert.match(document.querySelector("[role=alert]").textContent, /dataset changed/);
          assert.deepEqual(JSON.parse(session.get(journalKey)), original);
          await click("Recall learned moves");
          assert.match(document.querySelector("[role=alert]").textContent, /dataset changed/);
          assert.equal(recallDeliveries, 0);
          assert.deepEqual(drills[0], { session_id: drills[0].session_id, color: "white",
            repertoire_ids: ["italian"], line: "second", dataset: "original" });

          await chooseLine(scenario.names[1]);
          await click("Recall learned moves");
          assert.equal(recallDeliveries, 1);
          assert.equal(drills[1].dataset, "replacement");
          await click("Try again");
          assert.match(document.querySelector("[role=alert]").textContent, /Session expired/);
          dataset = "original";
          await click("Retry");
          assert.match(document.querySelector("[role=alert]").textContent, /dataset changed/);
          assert.equal(recallDeliveries, 1);
          assert.notEqual(drills[2].session_id, drills[1].session_id);
          assert.deepEqual(drills[2], { ...drills[1], session_id: drills[2].session_id });

          dataset = "replacement";
          await chooseLine(scenario.names[1]);
          trace.length = 0;
        } else if (scenario.leave) {
          await until(() => replayHeld, "the original delivery is in flight");
          await click("Openings");
          await act(async () => recovery.resolve());
          assert.deepEqual(trace, [original]);
          assert.equal(session.has(journalKey), false);
          assert.equal(button("Openings").getAttribute("aria-current"), "page");
          assert.deepEqual(scopeEffects, []);
          assert.deepEqual(unexpected, []);
          return;
        } else if (scenario.uncertain) {
          assert.deepEqual(trace, [original], "no new revision read or replacement start while the original delivery is uncertain");
          assert.deepEqual(JSON.parse(session.get(journalKey)), original);
          assert.match(document.querySelector("[role=alert]").textContent, /Could not confirm/);
          trace.length = 0;
        }

        if (scenario.replace || scenario.uncertain) await click("Learn new moves");
        if (scenario.failStatus) {
          await until(() => button("Retry focused study status"), "Study status failure has a bounded recovery action");
          assert.equal(button("End focused study"), undefined);
          const commandsBeforeRetry = trace.filter(item => item.action);
          failFocusStatus = false;
          await click("Retry focused study status");
          assert.deepEqual(trace.filter(item => item.action), commandsBeforeRetry, "status Retry does not repeat the accepted start");
        }
        await until(() => button("End focused study"), "settled selection enters Study");
        const expected = scenario.rollDay ? 14 : Number(Boolean(scenario.accepted));
        const offset = Number(!scenario.replace);
        assert.deepEqual(trace.slice(0, offset), scenario.replace ? [] : [original]);
        assert.deepEqual(trace[offset], { revision: expected, day });
        const started = trace[offset + 1];
        assert.deepEqual(started, { action: "start", request: started.request, dataset,
          repertoire: "italian", color: "white", line: "second", expected, day });
        assert.notEqual(started.request, original.request);
        assert.deepEqual(scopeEffects, [
          ...(scenario.accepted ? [{ line: "first", dataset, day: firstDay }] : []),
          { line: "second", dataset, day },
        ]);
        assert.equal(session.has(journalKey), Boolean(scenario.replace));
        assert.deepEqual(additions, [], "starting a focus never adds a slot");
        if (!scenario.replace) {
          await click("Add 1 opening slot for today");
          assert.equal(additions.length, 1);
          assert.deepEqual(additions[0], { request: additions[0].request, dataset, day,
            kind: "opening", quantity: 1, opening_focus: started.request });
        }
        if (scenario.failStatus) {
          await click("End focused study");
          assert.deepEqual(stops, [{ action: "stop", dataset, request: started.request }]);
          assert.ok(button("Learn new moves"));
        }
        assert.deepEqual(unexpected, []);
      } finally {
        recovery.resolve();
        await act(async () => root.unmount());
        for (const [key, descriptor] of Object.entries(previous)) {
          if (descriptor) Object.defineProperty(globalThis, key, descriptor);
          else delete globalThis[key];
        }
      }
    });
  }
});
