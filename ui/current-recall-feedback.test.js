import assert from "node:assert/strict";
import { test } from "node:test";
import { execFileSync } from "node:child_process";
import { mkdtempSync, readFileSync, writeFileSync, symlinkSync, rmSync } from "node:fs";
import { tmpdir } from "node:os";
import { join, resolve } from "node:path";
import { fileURLToPath } from "node:url";

// Mount the current Tactics consumer and use its normal game puzzle player.
// The existing fixture exercises receipt delivery and journal recovery.
test("game practice explains recall feedback without affecting recovery", () => {
  const ui = fileURLToPath(new URL(".", import.meta.url));
  const root = mkdtempSync(join(tmpdir(), "tempo-current-recall-"));
  try {
    for (const name of ["src", "node_modules"]) symlinkSync(resolve(ui, name), join(root, name), "dir");
    for (const name of ["board-fixture.js", "package.json"]) symlinkSync(resolve(ui, name), join(root, name));
    const original = readFileSync(join(ui, "tactic-backlogs.test.js"), "utf8");
    assert.equal((original.match(/game_study: "review_queued"/g) || []).length, 1);
    assert.equal((original.match(/Queued for Study review/g) || []).length, 2);
    const env = { ...process.env };
    delete env.NODE_TEST_CONTEXT;
    for (const [value, text] of [
      ["recall_pending", "Awaiting a from-memory solve in Study"],
      ["schedule_unchanged", "Study schedule unchanged"],
    ]) {
      const source = original.replace('game_study: "review_queued"', `game_study: "${value}"`)
        .replaceAll("Queued for Study review", text);
      const fixture = join(root, "tactic-backlogs.test.js");
      writeFileSync(fixture, source);
      const output = execFileSync(process.execPath, ["--test", fixture], {
        cwd: root, env, encoding: "utf8", timeout: 90000, maxBuffer: 10_000_000,
      });
      assert.match(output, /tests [1-9]/);
      assert.match(output, /fail 0/);
    }
  } finally { rmSync(root, { recursive: true, force: true }); }
});
