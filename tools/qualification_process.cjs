// Keep fixture crashes visible even when the last HTTP assertion already passed.
const { spawn } = require("node:child_process");
const { setTimeout: delay } = require("node:timers/promises");
const assert = require("node:assert/strict");

const fixtures = new WeakMap();

function spawnFixture(file, args, options = {}) {
  const stdio = options.stdio === "inherit" ? ["inherit", "inherit"] : options.stdio;
  const child = spawn(file, args, { ...options, stdio: [...(stdio ?? ["pipe", "pipe"]).slice(0, 2), "pipe"] });
  let diagnostics = "";
  let panicked = false;
  child.stderr.setEncoding("utf8");
  child.stderr.on("data", chunk => {
    diagnostics = (diagnostics + chunk).slice(-20000);
    panicked ||= /thread '.*'[^\n]* panicked at /.test(diagnostics);
    process.stderr.write(chunk);
  });
  fixtures.set(child, new Promise(resolve => {
    child.once("error", error => resolve({ error }));
    child.once("close", (code, signal) => resolve({ code, signal, panicked, diagnostics }));
  }));
  return child;
}

async function finishFixture(child, { expectSigterm = false } = {}) {
  const done = fixtures.get(child);
  const result = await Promise.race([done, delay(8000, null, { ref: false })]);
  if (!result) {
    child.kill("SIGKILL");
    await Promise.race([done, delay(5000, null, { ref: false })]);
    throw new Error("Fixture failed to stop within eight seconds");
  }
  if (result.error) throw result.error;
  assert(!result.panicked &&
    (result.code === 0 || (expectSigterm && result.signal === "SIGTERM")),
    `Fixture stopped unexpectedly (exit ${result.code}, signal ${result.signal})\n${result.diagnostics}`);
}

async function stopFixture(child, options) {
  if (!child) return;
  const requested = child.exitCode === null && child.signalCode === null && child.kill("SIGTERM");
  await finishFixture(child, options);
  assert(requested, "Fixture exited before the requested stop");
}

module.exports = { finishFixture, spawnFixture, stopFixture };
