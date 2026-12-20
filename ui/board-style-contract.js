import assert from "node:assert/strict";

// Tempo may style the public Board root and its documented custom properties;
// Chessground's DOM, classes, pieces and coordinate elements belong to Board.
export function assertBoardStyleBoundary(applicationCss) {
  const rules = applicationCss.replace(/\/\*[\s\S]*?\*\//g, "");
  const selectors = [...rules.matchAll(/([^{}]+)\{/g)]
    .flatMap(match => match[1].split(",")).map(selector => selector.trim());
  for (const selector of selectors) {
    assert.doesNotMatch(selector,
      /\.cg-[\w-]+|\b(?:cg-board|cg-container|cg-helper|cg-auto-pieces)\b|\.tempo-board-[\w-]+|\.tempo-(?:coordinates|theme|pieces)-[\w-]+|(?:^|[\s>+~,(])(?:coords?|piece|square)(?=$|[\s.#:[>+~,)])/,
      `application selector must not access Board renderer internals: ${selector}`);
    const root = /\.(?:tempo-board|board-display)(?![\w-])/.exec(selector);
    if (root) {
      const tail = selector.slice(root.index + root[0].length);
      assert.match(tail, /^(?::(?:focus|focus-visible|hover|active|disabled))*$/,
        `application selector must stop at the Board root: ${selector}`);
    }
  }
}
