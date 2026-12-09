import assert from "node:assert/strict";
import { createRequire } from "node:module";
import { test } from "node:test";
import { fileURLToPath } from "node:url";
import { build } from "esbuild";
import { parseHTML } from "linkedom";
import { act, createElement } from "react";
import { createRoot } from "react-dom/client";
import { appearanceBootstrap, createAppearance } from "./src/appearance.js";

async function loadSettings() {
  const dir = fileURLToPath(new URL(".", import.meta.url));
  const { outputFiles: [bundle] } = await build({
    absWorkingDir: dir, bundle: true,
    stdin: { contents: 'export { Settings } from "./src/settings.jsx"; export { Notifications } from "./src/notifications.jsx";', resolveDir: dir },
    platform: "node", format: "cjs", external: ["react", "react-dom"], write: false,
  });
  const module = { exports: {} };
  new Function("require", "module", "exports", bundle.text)(createRequire(import.meta.url), module, module.exports);
  return module.exports;
}

test("mounted Settings fences token changes to its observed profile and retains the draft", async t => {
  const { Settings, Notifications } = await loadSettings();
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
      appearance: createAppearance(), sounds: { subscribe: () => () => {}, getEnabled: () => false },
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

test("two Settings clients retain a stale draft on conflict and protect edited usernames from a held read", async t => {
  const { Settings, Notifications } = await loadSettings();
  const { window, document } = parseHTML("<html><body><main id='a'></main><main id='b'></main></body></html>");
  Object.assign(globalThis, { window, document, IS_REACT_ACT_ENVIRONMENT: true });
  let current = { dataset: "A", revision: 0, paused: false, ordering: "maia", opening_limit: 10, tactic_limit: 20 };
  let accounts = { chesscom: "old", lichess: "old" };
  const accountWrites = [];
  const heldNames = [];
  t.mock.method(globalThis, "fetch", (path, request) => {
    if (path === "/api/settings" && request.method !== "POST") return new Promise(resolve => heldNames.push(resolve));
    if (path === "/api/settings" && request.method === "POST") {
      const changes = JSON.parse(request.body);
      accountWrites.push(changes);
      accounts = { ...accounts, ...changes };
      return Promise.resolve(Response.json(accounts));
    }
    if (path === "/api/settings/new-openings") {
      if (request.method !== "POST") return Promise.resolve(Response.json(current));
      const submitted = JSON.parse(request.body);
      if (submitted.dataset !== current.dataset || submitted.revision !== current.revision)
        return Promise.resolve(Response.json({ code: "daily_queue_settings_conflict", error: "Settings changed.", current }, { status: 409 }));
      current = { ...submitted, revision: current.revision + 1 };
      return Promise.resolve(Response.json(current));
    }
    return Promise.resolve(Response.json({}));
  });
  const a = createRoot(document.querySelector("#a"));
  const b = createRoot(document.querySelector("#b"));
  const props = { appearance: createAppearance(), sounds: { subscribe: () => () => {}, getEnabled: () => false }, pieceGlide: { duration: 100 }, openingPlayback: { delay: 250 } };
  const queue = id => document.querySelector(`#${id} [aria-labelledby="daily-queue-settings"]`);
  const submit = id => act(async () => queue(id).querySelector("form").dispatchEvent(new window.Event("submit", { bubbles: true, cancelable: true })));
  try {
    await act(async () => { a.render(createElement(Notifications, null, createElement(Settings, props))); b.render(createElement(Notifications, null, createElement(Settings, props))); });
    const username = document.querySelector('#a [aria-labelledby="game-account-settings"] input');
    await act(async () => { username.value = "typed"; username.dispatchEvent(new window.Event("input", { bubbles: true })); });
    await act(async () => { for (const resolve of heldNames) resolve(Response.json({ chesscom: "old", lichess: "old" })); });
    assert.equal(username.value, "typed");
    const secondAccount = document.querySelectorAll('#b [aria-labelledby="game-account-settings"] input')[1];
    await act(async () => { secondAccount.value = "second"; secondAccount.dispatchEvent(new window.Event("input", { bubbles: true })); });
    for (const id of ["a", "b"]) await act(async () => {
      document.querySelector(`#${id} [aria-labelledby="game-account-settings"] form`).dispatchEvent(new window.Event("submit", { bubbles: true, cancelable: true }));
    });
    assert.deepEqual(accountWrites, [{ chesscom: "typed" }, { lichess: "second" }]);
    assert.deepEqual(accounts, { chesscom: "typed", lichess: "second" });
    const select = queue("a").querySelector("select");
    await act(async () => { select.querySelector('option[value="standard"]').selected = true; select.dispatchEvent(new window.Event("change", { bubbles: true })); });
    await submit("a");
    assert.equal(current.revision, 1);
    await submit("b");
    assert.match(queue("b").querySelector('[role="alert"]').textContent, /changed/);
    assert.equal(queue("b").querySelector("select").value, "maia");
    assert.equal(current.ordering, "standard");
    assert.match(queue("b").textContent, /Current settings/);
  } finally {
    await act(async () => { a.unmount(); b.unmount(); });
    delete globalThis.IS_REACT_ACT_ENVIRONMENT; delete globalThis.document; delete globalThis.window;
  }
});


test("Settings saves and restores dark mode locally and surfaces a failed save", async t => {
  const { Settings, Notifications } = await loadSettings();
  const { window, document } = parseHTML("<html><body><main></main></body></html>");
  const saved = new Map();
  let canSave = true;
  window.localStorage = {
    getItem: key => saved.get(key) ?? null,
    setItem(key, value) {
      if (!canSave) throw new Error("Storage unavailable");
      saved.set(key, value);
    },
  };
  Object.assign(globalThis, { window, document, IS_REACT_ACT_ENVIRONMENT: true });
  const requests = t.mock.method(globalThis, "fetch", async () => Response.json({}));
  const mountPoint = document.querySelector("main");
  const checkbox = () => [...mountPoint.querySelectorAll("label")]
    .find(label => label.textContent.trim() === "Dark mode").querySelector("input");
  let root;
  let appearance;
  const mount = async () => {
    new Function("window", "document", appearanceBootstrap)(window, document);
    appearance = createAppearance();
    root = createRoot(mountPoint);
    await act(async () => root.render(createElement(Notifications, null, createElement(Settings, {
      appearance, sounds: { subscribe: () => () => {}, getEnabled: () => false },
      pieceGlide: { duration: 100 }, openingPlayback: { delay: 250 },
    }))));
  };
  const toggle = checked => act(async () => {
    checkbox().checked = checked;
    checkbox().dispatchEvent(new window.Event("click", { bubbles: true }));
  });
  try {
    await mount();
    assert.equal(checkbox().checked, false);
    assert.equal(document.documentElement.dataset.appearance, "light");
    const startupRequests = requests.mock.callCount();
    await toggle(true);
    assert.equal(document.documentElement.dataset.appearance, "dark");
    assert.equal(appearance.get(), "dark");
    assert.deepEqual([...saved.values()], ["dark"]);
    assert.equal(requests.mock.callCount(), startupRequests);

    canSave = false;
    await toggle(false);
    const error = document.getElementById(checkbox().getAttribute("aria-describedby"));
    assert.match(error?.textContent ?? "", /couldn’t save/);
    assert.equal(checkbox().checked, true);
    assert.equal(document.documentElement.dataset.appearance, "dark");
    assert.deepEqual([...saved.values()], ["dark"]);
    assert.equal(requests.mock.callCount(), startupRequests);

    await act(async () => root.unmount());
    document.documentElement.removeAttribute("data-appearance");
    await mount();
    assert.equal(checkbox().checked, true);
    assert.equal(document.documentElement.dataset.appearance, "dark");
    canSave = true;
    await toggle(false);
    assert.equal(document.documentElement.dataset.appearance, "light");
    assert.deepEqual([...saved.values()], ["light"]);

    assert.throws(() => appearance.save("system"), /valid appearance/);
    saved.set([...saved.keys()][0], "unsupported");
    assert.equal(createAppearance().get(), "light");
  } finally {
    await act(async () => root?.unmount());
    delete globalThis.IS_REACT_ACT_ENVIRONMENT;
    delete globalThis.document;
    delete globalThis.window;
  }
});
