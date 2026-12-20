import test from "node:test";
import assert from "node:assert/strict";
import { readFile } from "node:fs/promises";
import { build } from "esbuild";

// Tempo may style the public Board root and its documented custom properties.
// Its stylesheet must not depend on Board's renderer-owned descendant markup.
test("mounted board styling stays inside the Board owner", async () => {
  const applicationCss = await readFile(new URL("./src/style.css", import.meta.url), "utf8");
  assert.doesNotMatch(applicationCss, /\.board-display\s+[^,{]+|\.cg-[\w-]+|\b(?:cg-board|cg-container|cg-helper|cg-auto-pieces)\b|\.tempo-(?:coordinates|theme|pieces)-[\w-]+/,
    "application CSS must not select the Board's renderer-owned descendants");

  const { outputFiles: [css] } = await build({
    stdin: { contents: '@import "@tempo-v2/core-components/styles.css";', resolveDir: new URL(".", import.meta.url).pathname, loader: "css" },
    bundle: true, write: false, loader: { ".svg": "dataurl" },
  });
  assert.match(css.text, /\.tempo-board \.cg-shapes g line\s*\{[^}]*filter:\s*drop-shadow/s,
    "the consumed Core stylesheet owns the arrow outline");
  assert.match(css.text, /\.tempo-board \.tempo-coordinates-inset coords/,
    "the consumed Core stylesheet owns edge-coordinate styling");
});
