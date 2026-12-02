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
      import {RepertoireConsistency} from "./src/repertoire_consistency.jsx";
      import {Notifications} from "./src/notifications.jsx";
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
      } else if (window.mountConsistency) {
        root.render(<Notifications><RepertoireConsistency/></Notifications>);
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

    const selection = { dataset: "table-dataset", repertoire: "sample", color: "white" };
    const fen = "rnbqkbnr/pppppppp/8/8/8/8/PPPPPPPP/RNBQKBNR w KQkq - 0 1";
    const pairs = [
      { address: { basis: { selection }, positions: ["first", "second"] }, distance: 8,
        replies: [{ fen, san: "e4", cross_san: "d4" }, { fen, san: "d4", cross_san: "e4" }] },
      { address: { basis: { selection }, positions: ["third", "fourth"] }, distance: 2,
        replies: [{ fen, san: "c4", cross_san: "Nf3" }, { fen, san: "Nf3", cross_san: "c4" }] },
    ];
    const calls = [];
    await page.route("http://consistency-table.test/**", async route => {
      const endpoint = new URL(route.request().url()).pathname;
      if (endpoint === "/") return route.fulfill({ contentType: "text/html", body: "<body></body>" });
      calls.push(endpoint);
      if (endpoint === "/api/context" || endpoint === "/api/openings/consistency/context") {
        return route.fulfill({ json: { dataset: selection.dataset } });
      }
      if (endpoint === "/api/openings/repertoires") {
        return route.fulfill({ json: [{ id: "sample", color: "white", example_line: "Sample" }] });
      }
      if (endpoint === "/api/openings/consistency/scan") {
        assert.deepEqual(route.request().postDataJSON(), { selection, after: null });
        return route.fulfill({ json: { positions: 4, matches: 2, pairs, next: null } });
      }
      if (endpoint === "/api/openings/consistency/routes") {
        const { positions } = route.request().postDataJSON();
        return route.fulfill({ json: { lines: positions } });
      }
      if (endpoint === "/api/openings/consistency/engine") {
        assert.deepEqual(route.request().postDataJSON(), pairs[1].address);
        const score = { kind: "centipawns", white: 25 };
        const line = { score, variation: "1. c4" };
        const board = { saved: line, alternative: line, best: score, best_san: "c4", gain_cp: 0 };
        return route.fulfill({ json: { status: "compared", depth: 8, boards: [board, board],
          assessment: { kind: "mixed" } } });
      }
      throw new Error("Unexpected request " + endpoint);
    });
    await page.goto("http://consistency-table.test/");
    await page.evaluate(() => { window.mountConsistency = true; });
    await page.addScriptTag({ content: outputFiles[0].text });
    const picker = page.getByRole("combobox", {name: "Repertoire"});
    await picker.selectOption("sample/white");
    await page.getByRole("button", {name: "Scan repertoire"}).click();
    const pairTable = page.getByRole("table", {name: "Position pairs"});
    await page.getByText("first", {exact: true}).waitFor();
    assert.equal(calls.filter(path => path === "/api/context").length, 1);
    assert.equal(calls.filter(path => path.endsWith("/consistency/context")).length, 0);
    const beforeSort = calls.slice();
    await pairTable.getByRole("button", {name: "Replies"}).focus();
    await page.keyboard.press("Enter");
    assert.equal(await pairTable.locator("tbody tr").first().getByRole("button").textContent(), "c4 and Nf3");
    assert.equal(await pairTable.getByRole("button", {name: "e4 and d4"}).getAttribute("aria-pressed"), "true");
    assert.deepEqual(calls, beforeSort);
    await pairTable.getByRole("button", {name: "c4 and Nf3"}).click();
    await page.getByText("third", {exact: true}).waitFor();
    assert.equal(calls.at(-1), "/api/openings/consistency/routes");
    await page.getByRole("button", {name: "Check this pair with Stockfish"}).click();
    for (const position of [1, 2]) {
      const evaluations = page.getByRole("table", {name: `Position ${position} evaluations`});
      await evaluations.getByRole("cell", {name: "Best legal move"}).waitFor();
      assert.equal(await evaluations.getByRole("cell", {name: "+0.25", exact: true}).count(), 3);
    }
  } finally { await browser.close(); }
}
run().catch(error => { console.error(error); process.exitCode = 1; });
