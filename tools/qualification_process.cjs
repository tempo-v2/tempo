// Keep fixture crashes visible even when the last HTTP assertion already passed.
const { spawn, spawnSync } = require("node:child_process");
const { createInterface } = require("node:readline");
const { setTimeout: delay } = require("node:timers/promises");
const assert = require("node:assert/strict");

const fixtures = new WeakMap();

function spawnFixture(file, args, options = {}) {
  const stdio = options.stdio === "inherit" ? ["inherit", "inherit"] : options.stdio;
  const stdout = stdio?.[1];
  assert(stdout === undefined || ["pipe", "inherit", "ignore"].includes(stdout), "Unsupported fixture stdout");
  const child = spawn(file, args, { ...options, stdio: [stdio?.[0] ?? "pipe", "pipe", "pipe"] });
  const fixture = { stopRequested: false, acknowledged: false, done: null };
  createInterface({ input: child.stdout, crlfDelay: Infinity }).on("line", line => {
    if (fixture.stopRequested && line === "Tempo stopped cleanly") fixture.acknowledged = true;
  });
  if (stdout === "inherit") child.stdout.pipe(process.stdout, { end: false });
  let diagnostics = "";
  let panicked = false;
  child.stderr.setEncoding("utf8");
  child.stderr.on("data", chunk => {
    const combined = diagnostics + chunk;
    panicked ||= /thread '.*'[^\n]* panicked at /.test(combined);
    diagnostics = combined.slice(-20000);
    process.stderr.write(chunk);
  });
  fixture.done = new Promise(resolve => {
    child.once("error", error => resolve({ error }));
    child.once("close", (code, signal) => resolve({ code, signal, panicked, diagnostics }));
  });
  fixtures.set(child, fixture);
  return child;
}

async function waitForFixture(child) {
  const { done } = fixtures.get(child);
  const result = await Promise.race([done, delay(8000, null, { ref: false })]);
  if (!result) {
    child.kill("SIGKILL");
    await Promise.race([done, delay(5000, null, { ref: false })]);
    throw new Error("Fixture failed to stop within eight seconds");
  }
  if (result.error) throw result.error;
  return result;
}

function assertStopped(result, { allowSigterm = false } = {}) {
  const { code, signal, panicked, diagnostics } = result;
  assert(!panicked && (code === 0 || (allowSigterm && signal === "SIGTERM")),
    `Fixture stopped unexpectedly (exit ${code}, signal ${signal})\n${diagnostics}`);
}

async function finishFixture(child) {
  assertStopped(await waitForFixture(child));
}

function isRunning(child) {
  if (!child.pid || child.exitCode !== null || child.signalCode !== null) return false;
  // The OS may already have a zombie before Node delivers its exit event.
  const state = spawnSync("/bin/ps", ["-o", "stat=", "-p", String(child.pid)], {
    encoding: "utf8", timeout: 1000,
  });
  if (state.error) throw state.error;
  if (state.status === 1 && !state.stdout.trim() && !state.stderr.trim()) return false;
  assert.equal(state.status, 0, state.stderr);
  const value = state.stdout.trim();
  assert(value, "Fixture process state is missing");
  return !value.startsWith("Z");
}

async function stopFixture(child, { requireAcknowledgement = true } = {}) {
  if (!child) return;
  const fixture = fixtures.get(child);
  try {
    fixture.stopRequested = isRunning(child) && child.kill("SIGTERM");
  } catch (error) {
    child.kill("SIGKILL");
    await waitForFixture(child);
    throw error;
  }
  const result = await waitForFixture(child);
  assert(fixture.stopRequested, "Fixture exited before the requested stop");
  assertStopped(result, { allowSigterm: !requireAcknowledgement });
  assert(!requireAcknowledgement || fixture.acknowledged, "Fixture exited without acknowledging a clean stop");
}

module.exports = { finishFixture, spawnFixture, stopFixture };
