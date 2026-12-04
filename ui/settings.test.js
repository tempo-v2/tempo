import assert from "node:assert/strict";
import { createRequire } from "node:module";
import { test } from "node:test";
import { fileURLToPath } from "node:url";
import { build } from "esbuild";
import { parseHTML } from "linkedom";
import { act, createElement } from "react";
import { createRoot } from "react-dom/client";

test("mounted Settings fences token changes to its observed profile and retains the draft", async t => {
  const dir = fileURLToPath(new URL(".", import.meta.url));
  const { outputFiles: [bundle] } = await build({
    absWorkingDir: dir, bundle: true,
    stdin: { contents: 'export { Settings } from "./src/settings.jsx"; export { Notifications } from "./src/notifications.jsx";', resolveDir: dir },
    platform: "node", format: "cjs", external: ["react", "react-dom"], write: false,
  });
  const module = { exports: {} };
  new Function("require", "module", "exports", bundle.text)(createRequire(import.meta.url), module, module.exports);
  const { Settings, Notifications } = module.exports;
  const { window, document } = parseHTML("<html><body><main></main></body></html>");
  Object.assign(globalThis, { window, document, IS_REACT_ACT_ENVIRONMENT: true });
  const root = createRoot(document.querySelector("main"));
  const tokenByProfile = new Map([["A", "token_a"], ["B", "token_b"]]);
  let active = "A";
  let settleRead;
  const commands = [];
  t.mock.method(globalThis, "fetch", (path, request) => {
    if (path !== "/api/settings/lichess-explorer") return Promise.resolve(Response.json({}));
    if (request.method !== "POST") {
      return new Promise(resolve => { settleRead = () => resolve(Response.json({
        profile: active, configured: tokenByProfile.has(active),
      })); });
    }
    const command = JSON.parse(request.body);
    commands.push(command);
    if (command.profile !== active) return Promise.resolve(Response.json({
      code: "explorer_profile_changed", error: "The Tempo profile changed.",
    }, { status: 409 }));
    if (command.change.kind === "remove") tokenByProfile.delete(active);
    else tokenByProfile.set(active, command.change.token);
    return Promise.resolve(Response.json({ profile: active, configured: tokenByProfile.has(active) }));
  });
  const section = () => document.querySelector('[aria-labelledby="lichess-explorer-settings"]');
  const field = () => section().querySelector("input");
  const button = text => [...section().querySelectorAll("button")].find(node => node.textContent === text);
  const type = value => act(async () => {
    field().value = value;
    field().dispatchEvent(new window.Event("input", { bubbles: true }));
  });
  const submit = () => act(async () => section().querySelector("form").dispatchEvent(
    new window.Event("submit", { bubbles: true, cancelable: true }),
  ));
  const click = text => act(async () => button(text).click());

  try {
    await act(async () => root.render(createElement(Notifications, null, createElement(Settings, {
      sounds: { subscribe: () => () => {}, getEnabled: () => false },
      pieceGlide: { duration: 100 }, openingPlayback: { delay: 250 },
    }))));
    await type("draft_a");
    assert.equal(button("Save token").disabled, true, "typing cannot arm a write before status");
    await submit();
    assert.deepEqual(commands, []);
    await act(async () => settleRead());
    assert.equal(button("Replace token").disabled, false);

    active = "B";
    await click("Remove token");
    assert.deepEqual(commands, [{ profile: "A", change: { kind: "remove" } }]);
    assert.equal(tokenByProfile.get("B"), "token_b");
    assert.equal(field().value, "draft_a");
    assert.equal(button("Save token").disabled, true);
    assert.match(section().querySelector('[role="alert"]').textContent, /profile changed/);
    await submit();
    assert.equal(commands.length, 1);

    await click("Retry connection status");
    assert.equal(button("Save token").disabled, true);
    await act(async () => settleRead());
    assert.equal(button("Replace token").disabled, false);
    assert.equal(field().value, "draft_a");
    assert.equal(commands.length, 1, "re-reading the profile cannot retry the old write");
    await type("draft_b");
    await submit();
    assert.deepEqual(commands[1], { profile: "B", change: { kind: "save", token: "draft_b" } });
    assert.equal(tokenByProfile.get("B"), "draft_b");

    await type("draft_again");
    active = "A";
    await submit();
    assert.deepEqual(commands[2], { profile: "B", change: { kind: "save", token: "draft_again" } });
    assert.equal(tokenByProfile.get("A"), "token_a");
    assert.equal(field().value, "draft_again");
    assert.equal(button("Save token").disabled, true);
  } finally {
    await act(async () => root.unmount());
    delete globalThis.IS_REACT_ACT_ENVIRONMENT;
    delete globalThis.document;
    delete globalThis.window;
  }
});
