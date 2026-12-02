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
      createRoot(document.body).render(<Example/>);` },
    bundle: true, write: false,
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
  } finally { await browser.close(); }
}
run().catch(error => { console.error(error); process.exitCode = 1; });
