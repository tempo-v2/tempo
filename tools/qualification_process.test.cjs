const assert = require("node:assert/strict");
const { execFileSync } = require("node:child_process");
const { once } = require("node:events");
const { test } = require("node:test");
const { finishFixture, spawnFixture, stopFixture } = require("./qualification_process.cjs");

async function running(onStop, stdout) {
  const child = spawnFixture(process.execPath, ["-e", `
    process.on("SIGTERM", () => { ${onStop} });
    console.log("ready");
    setInterval(() => {}, 1000);
  `], { stdio: ["ignore", stdout, "pipe"] });
  await once(child.stdout, "data");
  return child;
}

test("the candidate acknowledges clean stop across stdout modes", async () => {
  for (const stdout of ["pipe", "inherit", "ignore"]) {
    const child = await running(`
      process.stdout.write("Tempo stopped ");
      setImmediate(() => process.stdout.write("cleanly\\n", () => process.exit(0)));
    `, stdout);
    await stopFixture(child);
  }
});

test("exit zero alone and a nonzero acknowledged exit both fail", async () => {
  await assert.rejects(stopFixture(await running("process.exit(0)", "pipe")), /acknowledging a clean stop/);
  const child = await running('process.stdout.write("Tempo stopped cleanly\\n", () => process.exit(7))', "pipe");
  await assert.rejects(stopFixture(child), /exit 7/);
});

test("stderr panic survives diagnostic truncation", () => {
  const onStop = `
    console.log("Tempo stopped cleanly");
    process.stderr.write("thread 'study' panicked at fixture\\n" + "x".repeat(30000), () => process.exit(0));
  `;
  // Capture the deliberately large diagnostic outside the test runner's output.
  execFileSync(process.execPath, ["-e", `
    const assert = require("node:assert/strict");
    const { once } = require("node:events");
    const { spawnFixture, stopFixture } = require(${JSON.stringify(require.resolve("./qualification_process.cjs"))});
    (async () => {
      const child = spawnFixture(process.execPath, ["-e", ${JSON.stringify(
        "process.on('SIGTERM', () => {" + onStop + "}); console.log('ready'); setInterval(() => {}, 1000);"
      )}]);
      await once(child.stdout, "data");
      await assert.rejects(stopFixture(child), /Fixture stopped unexpectedly/);
    })().catch(error => { console.error(error); process.exitCode = 1; });
  `], { timeout: 5000, stdio: ["ignore", "pipe", "pipe"] });
});

test("a zero-exit zombie cannot stand in for either type of requested stop", async () => {
  for (const requireAcknowledgement of [true, false]) {
    const child = spawnFixture("/usr/bin/true", [], { stdio: ["ignore", "ignore", "pipe"] });
    const deadline = Date.now() + 2000;
    // Synchronous observation holds Node's exit callback until we check the OS state.
    for (;;) {
      const status = execFileSync("/bin/ps", ["-o", "stat=", "-p", String(child.pid)], {
        encoding: "utf8", timeout: 1000,
      }).trim();
      if (status.startsWith("Z")) break;
      assert(Date.now() < deadline, "Could not observe the zero-exit zombie");
    }
    assert.equal(child.exitCode, null);
    await assert.rejects(stopFixture(child, { requireAcknowledgement }), /exited before the requested stop/);
  }
});

test("a legacy stop and an explicitly self-finishing fixture remain supported", async () => {
  const child = await running("process.exit(0)", "pipe");
  await stopFixture(child, { requireAcknowledgement: false });
  await finishFixture(spawnFixture("/usr/bin/true", []));
});
