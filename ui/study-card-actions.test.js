import assert from "node:assert/strict";
import { createRequire } from "node:module";
import { fileURLToPath } from "node:url";
import { test } from "node:test";
import { build } from "esbuild";

test("a known Bury receipt survives journal cleanup failure and is never reposted", async t => {
  const { outputFiles: [bundle] } = await build({
    absWorkingDir: fileURLToPath(new URL(".", import.meta.url)),
    entryPoints: ["src/study_card_actions.js"],
    bundle: true,
    format: "cjs",
    platform: "node",
    write: false,
    plugins: [{
      name: "card-journal-fixture",
      setup(builder) {
        builder.onResolve({ filter: /answer-journal\.js$/ }, () => ({ path: "journal", namespace: "fixture" }));
        builder.onLoad({ filter: /^journal$/, namespace: "fixture" }, () => ({
          contents: `
            export const cardActionScope = () => "study";
            export const saveCardAction = command => globalThis.testCardJournal.save(command);
            export const acknowledgeCardAction = command => globalThis.testCardJournal.clear(command);
          `,
        }));
      },
    }],
  });
  let pending;
  let fails = true;
  globalThis.testCardJournal = {
    async save(command) {
      assert.ok(!pending || pending.request === command.request);
      pending = command;
    },
    async clear(command) {
      if (fails) throw new Error("IndexedDB cleanup failed");
      if (pending?.request === command.request) pending = undefined;
    },
  };
  const requests = [];
  t.mock.method(globalThis, "fetch", async (path, options) => {
    assert.equal(path, "/api/study/card-action");
    requests.push(JSON.parse(options.body));
    return Response.json({ kind: "buried", until: "2026-12-04" });
  });
  const module = { exports: {} };
  try {
    new Function("require", "module", "exports", bundle.text)(createRequire(import.meta.url), module, module.exports);
    const { deliverCardAction } = module.exports;
    const command = { dataset: "fixture", request: "one", action: { kind: "bury" } };
    assert.deepEqual(await deliverCardAction(command), { kind: "buried", until: "2026-12-04" });
    assert.equal(pending, command);
    assert.equal((await deliverCardAction(command)).kind, "buried");
    assert.deepEqual(requests, [command]);
    fails = false;
    await deliverCardAction(command);
    await Promise.resolve();
    assert.equal(pending, undefined);
    assert.deepEqual(requests, [command]);
  } finally {
    delete globalThis.testCardJournal;
  }
});
