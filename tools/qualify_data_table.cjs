const assert = require("node:assert/strict");
const path = require("node:path");
const { chromium } = require("playwright-core");
const { build } = require("../ui/node_modules/esbuild");

async function run() {
  const { outputFiles } = await build({
    stdin: { loader: "jsx", resolveDir: path.resolve(__dirname, "../ui"), contents: `
      import React, {useState} from "react";
      import {createRoot} from "react-dom/client";
      import {TempoDataTable} from "./src/tempo_data_table.jsx";
      import {GapReview} from "./src/gap_review.jsx";
      import {Chess} from "chess.js";
      const rows = Object.freeze([3, 1, 2]);
      const columns = { number: {label: "Value", compare: (a,b) => a-b, render: n => n},
        text: {label: "Description", render: n => "Row " + n} };
      function Example() {
        const [sortBy, onSortChange] = useState(null);
        const [reverse, setReverse] = useState(false);
        return <><button onClick={() => setReverse(!reverse)}>Swap columns</button>
          <TempoDataTable label="Sample" rows={rows} rowKey={n => n} columns={columns}
            columnOrder={reverse ? ["text", "number"] : ["number", "text"]}
            maxRows={2} sortBy={sortBy} onSortChange={onSortChange}/></>;
      }
      const root = createRoot(document.body, {
        onUncaughtError: error => document.body.dataset.failure = error.message,
      });
      if (window.invalidProps) {
        root.render(<TempoDataTable label="Invalid" rows={rows} rowKey={n => n}
          columns={{ ...columns, "1": columns.number }} columnOrder={["number"]}
          maxRows={2} {...window.invalidProps} />);
      } else if (window.mountReview) {
        root.render(<GapReview report="sample" index={0} fen={new Chess().fen()}
          color="white" start canReview canStage onStage={move => document.body.dataset.staged = move}/>);
      } else root.render(<Example/>);` },
    bundle: true, write: false, loader: { ".svg": "dataurl", ".css": "empty" },
  });
  const browser = await chromium.launch({ executablePath: process.env.TEMPO_QUALIFY_CHROME });
  try {
    const page = await browser.newPage();
    await page.addScriptTag({ content: outputFiles[0].text });
    const cells = page.locator("tbody td");
    await cells.first().waitFor();
    assert.deepEqual(await cells.allTextContents(), ["3", "Row 3", "1", "Row 1"]);
    await page.getByRole("button", {name:"Next"}).click();
    assert.deepEqual(await cells.allTextContents(), ["2", "Row 2"]);
    await page.getByRole("button", {name:"Value"}).click();
    assert.deepEqual(await cells.allTextContents(), ["1", "Row 1", "2", "Row 2"]);
    await page.getByRole("button", {name:"Swap columns"}).click();
    assert.deepEqual(await cells.allTextContents(), ["Row 1", "1", "Row 2", "2"]);
    await page.getByRole("button", {name:"Value"}).click();
    assert.deepEqual(await cells.allTextContents(), ["Row 3", "3", "Row 2", "2"]);

    for (const [props, error] of [
      [{ columnOrder: [1, "1"] }, "Invalid visible columns"],
      ...[false, 0, ""].map(sortBy => [{ sortBy }, "Invalid sort"]),
    ]) {
      await page.goto("about:blank");
      await page.evaluate(value => { window.invalidProps = value; }, props);
      await page.addScriptTag({ content: outputFiles[0].text });
      await page.waitForFunction(message => document.body.dataset.failure === message, error, { timeout: 2000 });
    }

    const moves = ["h4", "a3", "a4", "b3", "b4", "c3", "c4", "d3", "d4"];
    const choices = moves.map((san, index) => ({
      san, first_move: san[0] + "2" + san, example: null, distance: null,
      score: { kind: "mate", winner: "white", moves: index + 1 },
    }));
    let reviews = 0;
    await page.route("http://table.test/**", route => {
      if (route.request().url() === "http://table.test/") {
        return route.fulfill({ contentType: "text/html", body: "<body></body>" });
      }
      assert.equal(new URL(route.request().url()).pathname, "/api/coverage/gaps/review");
      reviews++;
      return route.fulfill({ json: { report: "sample", gap: 0, status: "ranked",
        winning_mate: true, similarity_available: false, choices, best: choices[0] } });
    });
    await page.goto("http://table.test/");
    await page.evaluate(() => { window.mountReview = true; });
    await page.addScriptTag({ content: outputFiles[0].text });
    const table = page.getByRole("table", { name: "Candidate replies" });
    const recommended = table.getByRole("row").filter({ hasText: "Recommended" });
    await recommended.getByRole("button", { name: "h4" }).waitFor();
    await table.getByRole("button", { name: "Move", exact: true }).click();
    assert.equal(await recommended.count(), 0);
    assert.equal(await table.locator("tbody tr").count(), 8);
    await table.getByRole("button", { name: "a3", exact: true }).click();
    await page.getByRole("button", { name: "Next", exact: true }).click();
    await recommended.getByRole("button", { name: "h4" }).waitFor();
    await page.getByRole("button", { name: "Use reply" }).click();
    assert.equal(await page.locator("body").getAttribute("data-staged"), "a2a3");
    assert.equal(reviews, 1);
  } finally { await browser.close(); }
}
run().catch(error => { console.error(error); process.exitCode = 1; });
