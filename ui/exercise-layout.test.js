import { trackMobileViewport } from "./src/mobile_viewport.js";
import assert from "node:assert/strict";
import { createRequire } from "node:module";
import { test } from "node:test";
import { fileURLToPath } from "node:url";
import { build } from "esbuild";
import { parseHTML } from "linkedom";
import { act, createElement as h } from "react";
import { createRoot } from "react-dom/client";

test("Study heading changes leave the board slot and viewport budget alone", async t => {
  const dir = fileURLToPath(new URL(".", import.meta.url));
  const { outputFiles: [bundle] } = await build({
    absWorkingDir: dir, bundle: true, entryPoints: ["src/exercise_layout.jsx"],
    platform: "node", format: "cjs", external: ["react"], write: false,
  });
  const { window, document } = parseHTML('<html><body><div id="root"><div><main></main></div></div></body></html>');
  Object.assign(globalThis, { window, document, IS_REACT_ACT_ENVIRONMENT: true });
  window.matchMedia = () => ({ matches: false });
  window.visualViewport = Object.assign(new window.EventTarget(), { height: 640, scale: 1 });
  const stop = trackMobileViewport();
  const scroll = t.mock.fn();
  window.scrollBy = scroll;
  const root = createRoot(document.querySelector("main"));

  try {
    const module = { exports: {} };
    new Function("require", "module", "exports", bundle.text)(createRequire(import.meta.url), module, module.exports);
    const { ExerciseLayout } = module.exports;
    const board = h("div", { "data-board": "" });
    const mount = (status, identity, form = null) => act(async () => {
      root.render(h(ExerciseLayout, { label: "Study", board, detailIdentity: identity,
        top: h("div", null, h("span", { role: "status" }, status), form),
      }, h("p", null, "Your move")));
    });
    const app = document.querySelector("#root > div");
    const viewportHeight = () => document.documentElement.style.getPropertyValue("--visible-height");

    await mount("Updating…", "attempt-1");
    const slot = app.querySelector(".study-board");
    const details = app.querySelector(".study-detail");
    assert.equal(slot.nextElementSibling, details);
    assert.equal(viewportHeight(), "640px");

    const heading = details.querySelector(".study-top");
    let headingMeasurements = 0;
    heading.getBoundingClientRect = () => {
      headingMeasurements++;
      return { height: 1000 };
    };
    details.scrollTop = 120;
    await mount("Last reported counts — updating…", "attempt-1", h("form", null, h("input")));
    assert.equal(app.querySelector(".study-board"), slot);
    assert.equal(details.scrollTop, 120);
    assert.equal(viewportHeight(), "640px");

    window.visualViewport.height = 390;
    window.visualViewport.dispatchEvent(new window.Event("resize"));
    assert.equal(viewportHeight(), "390px");
    window.visualViewport.offsetTop = 84;
    window.visualViewport.dispatchEvent(new window.Event("scroll"));
    assert.equal(document.documentElement.style.getPropertyValue("--visible-top"), "84px");
    window.visualViewport.scale = 2;
    window.visualViewport.dispatchEvent(new window.Event("resize"));
    assert.ok(!viewportHeight());
    assert.equal(headingMeasurements, 0);
    assert.equal(scroll.mock.callCount(), 0);
    await mount("Ready", "attempt-2");
    assert.equal(details.scrollTop, 0);
  } finally {
    stop();
    await act(async () => root.unmount());
    delete globalThis.IS_REACT_ACT_ENVIRONMENT;
    delete globalThis.document;
    delete globalThis.window;
  }
});
