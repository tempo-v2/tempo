import assert from "node:assert/strict";
import { test } from "node:test";
import { execFileSync } from "node:child_process";
import { mkdtempSync, readFileSync, writeFileSync, symlinkSync, rmSync } from "node:fs";
import { tmpdir } from "node:os";
import { join, resolve } from "node:path";
import { fileURLToPath } from "node:url";

// The predecessor fixture mounts the real Tactics component, decoder and
// IndexedDB journal, including lost delivery and exact-command recovery.
test("predecessor Tactics recovers additive recall feedback", () => {
  const base = "182dd363ea1eddb8f194817c96206c9ee1a5c785";
  const ui = fileURLToPath(new URL(".", import.meta.url));
  const root = mkdtempSync(join(tmpdir(), "tempo-predecessor-recall-"));
  try {
    const archive = execFileSync("git", ["archive", "--format=tar", base, "ui"], { cwd: resolve(ui, ".."), maxBuffer: 100_000_000 });
    execFileSync("tar", ["-xf", "-", "-C", root], { input: archive });
    const predecessor = join(root, "ui");
    symlinkSync(resolve(ui, "node_modules"), join(predecessor, "node_modules"), "dir");
    const fixture = join(predecessor, "tactic-backlogs.test.js");
    const original = readFileSync(fixture, "utf8");
    assert.equal((original.match(/game_study: "review_queued"/g) || []).length, 1);
    assert.equal((original.match(/assert\.match\(document\.body\.textContent, \/Queued for Study review\/\);/g) || []).length, 2);
    for (const value of ["recall_pending", "schedule_unchanged"]) {
      let source = original.replace('game_study: "review_queued"', `game_study: "${value}"`);
      source = source.replaceAll('assert.match(document.body.textContent, /Queued for Study review/);',
        'assert.doesNotMatch(document.body.textContent, /Study scheduling is unavailable/);');
      const boundary = '    assert.equal(button("Next puzzle"), undefined);\n    await click("Back to game puzzles");';
      assert.ok(source.includes(boundary));
      source = source.replace(boundary, `    assert.equal(button("Next puzzle"), undefined);
    const acceptedMoveCount = requests.filter(request => request.path === "/api/tactics/plays/move").length;
    await click("Back to game puzzles");
    assert.equal(requests.filter(request => request.path === "/api/tactics/plays/move").length, acceptedMoveCount, "accepted receipt is not redelivered");`);
      writeFileSync(fixture, source);
      const env = { ...process.env };
      delete env.NODE_TEST_CONTEXT;
      const output = execFileSync(process.execPath, ["--test", fixture], {
        cwd: predecessor, env, encoding: "utf8", timeout: 90000, maxBuffer: 10_000_000,
      });
      assert.match(output, /tests [1-9]/);
      assert.match(output, /fail 0/);
    }
  } finally { rmSync(root, { recursive: true, force: true }); }
});
