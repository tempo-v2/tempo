// Run with playwright-core available on NODE_PATH and Chromium/WebKit installed.
import { createRequire } from "node:module";
import assert from "node:assert/strict";
import { build } from "esbuild";
const { chromium, webkit } = createRequire(import.meta.url)("playwright-core");
const { outputFiles } = await build({
  stdin: { loader: "jsx", resolveDir: process.cwd(), contents: `
    import React from "react";
    import {createRoot} from "react-dom/client";
    import "@tempo-v2/core-components/styles.css";
    import "./src/style.css";
    import {PositionNote} from "./src/position_note.jsx";
    import {MistakeNote, MistakeSaveJournal} from "./src/mistake_note.jsx";
    import {ExerciseLayout} from "./src/exercise_layout.jsx";
    import {trackMobileViewport} from "./src/mobile_viewport.js";
    trackMobileViewport();
    const root = createRoot(document.querySelector("#root"));
    window.openPosition = () => root.render(<PositionNote address={{dataset:"test", game:"a", ply:1}}
      onClose={() => root.unmount()} />);
    root.render(<div><main>
      <MistakeSaveJournal dataset="test">
        <ExerciseLayout top={<span>Study</span>} board={<div/>}>
          <MistakeNote dataset="test" run={1} revision={1} color="white" active />
        </ExerciseLayout>
      </MistakeSaveJournal>
    </main></div>);
  ` }, loader: { ".svg": "dataurl" }, bundle: true, write: false, outdir: "out",
});
for (const engine of [chromium, webkit]) {
  const browser = await engine.launch(engine === chromium ? { executablePath: process.env.CHROME } : {});
  try {
    const page = await browser.newPage({ isMobile: true, hasTouch: true, viewport: { width: 393, height: 852 } });
    page.setDefaultTimeout(3000);
    page.on("pageerror", error => console.error(error));
    const writes = [];
    await page.route("**/*", route => {
      const request = route.request();
      if (request.isNavigationRequest()) return route.fulfill({ contentType: "text/html",
        body: '<meta name="viewport" content="width=device-width, initial-scale=1"><div id="root"></div>' });
      if (request.url().includes("/games/archive/")) return route.fulfill({
        json: { game: "a", ply: 1, revision: 1, text: "A private note" },
      });
      if (request.method() === "POST") {
        writes.push(request.postDataJSON());
        return route.fulfill({ json: { request: writes.at(-1).request, revision: 2 } });
      }
      return route.fulfill({ json: { revision: 1, movement: "h2h3",
        fen: "rnbqkbnr/pppppppp/8/8/8/8/PPPPPPPP/RNBQKBNR w KQkq - 0 1", note: { text: "", shapes: [] } } });
    });
    await page.goto("https://tempo.test/");
    await page.evaluate(() => Object.defineProperty(window, "visualViewport", {
      value: Object.assign(new EventTarget(), { scale: 1, height: 852, offsetTop: 0 }) }));
    await page.addStyleTag({ content: outputFiles.find(f => f.path.endsWith(".css")).text });
    await page.addScriptTag({ content: outputFiles.find(f => f.path.endsWith(".js")).text });
    const click = name => page.getByRole("button", { name, exact: true }).click();
    await click("Add note for h3");
    const draft = "Long note\n".repeat(100);
    await page.locator("textarea").fill(draft);
    for (const [width, height, visible, top, preview] of [
      [393, 852, 450, 75, true], [320, 568, 215, 35, true], [320, 568, 150, 35, false],
      [844, 390, 160, 40, true], [393, 852, 790, 0, true],
    ]) {
      await page.setViewportSize({width, height});
      await page.evaluate(([height, offsetTop]) => {
        Object.assign(visualViewport, {height, offsetTop}).dispatchEvent(new Event("resize"));
      }, [visible, top]);
      await page.waitForTimeout(150);
      const boxes = await page.locator("dialog.move-note textarea, .note-actions button, .note-preview .board-shell")
        .evaluateAll(nodes => nodes.map(node => {
          const { x, y, width, height } = node.getBoundingClientRect();
          return [node.className || node.tagName, x, y, width, height];
        }));
      console.log(engine.name(), width, visible, boxes);
      assert.equal(boxes.length, 5);
      if (width === 320 && preview) {
        const [text, board, save] = boxes;
        assert.ok(board[3] >= 80 && board[1] + board[3] <= text[1]);
        assert.ok(save[1] <= board[1] && save[2] >= board[2] + board[4]);
      }
      for (const [label, x, y, w, h] of boxes) {
        if (label === "board-shell" && !preview) { assert.equal(w, 0); continue; }
        assert.ok(x >= 0 && y >= top && x + w <= width && y + h <= top + visible && h >= 40, label);
      }
    }
    await click("Expand board to draw arrows");
    const surface = await page.locator(".drawing cg-board").boundingBox();
    const point = (file, rank) => [surface.x + surface.width * (file + .5) / 8,
      surface.y + surface.height * (8.5 - rank) / 8];
    // Ordinary touches must reach Core without a second editor interpreting them.
    await page.touchscreen.tap(...point(4, 4));
    await page.mouse.click(...point(2, 3), {button: "right"});
    await page.mouse.move(...point(7, 2));
    await page.mouse.down({button: "right"});
    await page.mouse.move(...point(7, 3));
    await page.mouse.up({button: "right"});
    await click("Write");
    assert.equal(await page.locator("textarea").evaluate(node => node === document.activeElement), true);
    assert.equal(await page.locator("textarea").inputValue(), draft);
    assert.equal(writes.length, 0);
    await click("Save");
    await page.getByText("Edit note", {exact: true}).waitFor();
    assert.equal(writes.length, 1);
    assert.equal(writes[0].note.text, draft);
    assert.deepEqual(writes[0].note.shapes, [["c3", null], ["h2", "h3"]]);
    await click("Edit note");
    await click("Cancel");
    assert.equal(writes.length, 1);
    await page.evaluate(() => {
      Object.assign(visualViewport, {height: 160, offsetTop: 25}).dispatchEvent(new Event("resize"));
      window.openPosition();
    });
    await page.getByRole("button", {name:"Save note"}).waitFor();
    for (const element of await page.locator(".position-note textarea, .position-note button").all()) {
      const box = await element.boundingBox();
      assert.ok(box.y >= 25 && box.y + box.height <= 185, JSON.stringify(box));
    }
    await click("Close");
  } finally { await browser.close(); }
}
