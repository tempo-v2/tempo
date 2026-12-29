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
  let current = { dataset: "A", revision: 0, paused: false, tactics_paused: false, ordering: "maia", opening_limit: 30, tactic_limit: 300 };
  let accounts = { chesscom: "old", lichess: "old" };
  const accountWrites = [];
  const heldNames = [];
  t.mock.method(globalThis, "fetch", (path, request) => {
    if (path === "/api/context") return Promise.resolve(Response.json({ dataset: current.dataset }));
    if (path.startsWith("/api/settings/queue-rebuild?")) return Promise.resolve(Response.json({
      day: "2026-12-12", request: null, request_day: null, state: "idle",
    }));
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
    const [openings, tactics] = queue("a").querySelectorAll('input[type="number"]');
    const [pauseOpenings, pauseTactics] = queue("a").querySelectorAll('input[role="switch"]');
    const toggle = (input, checked) => act(async () => {
      input.checked = checked;
      input.dispatchEvent(new window.Event("click", { bubbles: true }));
    });
    assert.deepEqual([openings.value, tactics.value], ["30", "300"]);
    assert.deepEqual([openings.getAttribute("max"), tactics.getAttribute("max")], [null, null]);
    const typeTarget = (input, value) => act(async () => {
      input.value = value;
      input.dispatchEvent(new window.Event("input", { bubbles: true }));
    });
    for (const invalid of ["1.00000000000000001", "9007199254740990.5", "9007199254740992"]) {
      await typeTarget(openings, invalid);
      await submit("a");
      assert.equal(current.revision, 0, `must not round and save ${invalid}`);
      assert.match(queue("a").querySelector('[role="alert"]').textContent, /whole number/);
    }
    await typeTarget(openings, "0");
    await typeTarget(tactics, String(Number.MAX_SAFE_INTEGER));
    await toggle(pauseOpenings, true);
    assert.equal(openings.disabled, true);
    assert.equal(tactics.disabled, false);
    await toggle(pauseOpenings, false);
    await toggle(pauseTactics, true);
    assert.equal(openings.disabled, false);
    assert.equal(tactics.disabled, true);
    const select = queue("a").querySelector("select");
    await act(async () => { select.querySelector('option[value="standard"]').selected = true; select.dispatchEvent(new window.Event("change", { bubbles: true })); });
    await submit("a");
    assert.equal(current.revision, 1);
    assert.deepEqual([current.paused, current.tactics_paused, current.opening_limit, current.tactic_limit],
      [false, true, 0, Number.MAX_SAFE_INTEGER]);
    await submit("b");
    assert.match(queue("b").querySelector('[role="alert"]').textContent, /changed/);
    assert.match(queue("b").querySelector('option[value="maia"]').textContent, /Personalized.*recent games/);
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

    const shuffle = () => [...mountPoint.querySelectorAll("label")]
      .find(label => label.textContent.trim() === "Shuffle boards and pieces").querySelector("input");
    assert.equal(shuffle().checked, true);
    await act(async () => {
      shuffle().checked = false;
      shuffle().dispatchEvent(new window.Event("click", { bubbles: true }));
    });
    assert.equal(saved.get("tempo-v2-shuffle-practice"), "off");
    await act(async () => root.unmount());
    await mount();
    assert.equal(shuffle().checked, false);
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

test("mounted Settings recovers a rebuild and polls only while visible", async t => {
  const { Settings, Notifications } = await loadSettings();
  const { window, document } = parseHTML("<html><body><main></main></body></html>");
  Object.assign(globalThis, { window, document, IS_REACT_ACT_ENVIRONMENT: true });
  const stored = new Map();
  const storage = Object.getOwnPropertyDescriptor(globalThis, "sessionStorage");
  Object.defineProperty(globalThis, "sessionStorage", { configurable: true, value: {
    getItem: key => stored.get(key) ?? null,
    setItem: (key, value) => stored.set(key, value),
    removeItem: key => stored.delete(key),
  } });
  let hidden = false;
  Object.defineProperty(document, "hidden", { get: () => hidden });
  const firstDay = "2026-12-12";
  const nextDay = "2026-12-13";
  let day = firstDay;
  const idle = () => ({ day, request: null, request_day: null, state: "idle" });
  let status = { day, request: "ABCDEF0123456789ABCDEF0123456789", request_day: day, state: "rebuilt" };
  let reads = 0;
  const commands = [];
  t.mock.method(globalThis, "fetch", async (path, options) => {
    if (path === "/api/context") return Response.json({ dataset: "test-dataset" });
    if (!path.startsWith("/api/settings/queue-rebuild")) return Response.json({});
    if (options.method === "POST") {
      const command = JSON.parse(options.body);
      commands.push(command);
      status = { day, request: command.request, request_day: command.day, state: "publishing" };
      throw new Error("Lost acceptance response");
    }
    reads++;
    const addressed = new URL(path, "http://localhost").searchParams.get("request");
    if (!addressed && status.request_day !== day && status.state === "rebuilt") return Response.json(idle());
    return Response.json({ ...status, day });
  });

  let root;
  const mount = () => act(async () => {
    root = createRoot(document.querySelector("main"));
    root.render(createElement(Notifications, null, createElement(Settings, {
      appearance: createAppearance(), sounds: { subscribe: () => () => {}, getEnabled: () => false },
      pieceGlide: { duration: 100 }, openingPlayback: { delay: 250 },
    })));
  });
  const button = () => [...document.querySelectorAll("button")].find(node => node.textContent === "Rebuild queue");
  const progress = () => document.querySelector(".queue-rebuild progress");
  try {
    await mount();
    assert.equal(button().disabled, false);
    assert.equal(document.querySelector(".queue-rebuild [role=status]").textContent, "Study queue rebuilt.");
    assert.deepEqual(commands, []);
    await act(async () => button().click());
    assert.equal(commands.length, 1);
    assert.equal(commands[0].dataset, "test-dataset");
    assert.equal(commands[0].day, firstDay);
    assert.equal(button().disabled, true);
    assert.equal(progress()?.hasAttribute("value"), false);
    assert.match(document.querySelector(".queue-rebuild [role=status]").textContent, /Publishing/);
    assert.equal(stored.size, 1);

    await act(async () => root.unmount());
    await mount();
    assert.equal(commands.length, 1);
    assert.ok(progress());
    await act(async () => {
      hidden = true;
      document.dispatchEvent(new window.Event("visibilitychange"));
    });
    const before = reads;
    status = { ...status, state: "rebuilt" };
    day = nextDay;
    await act(async () => new Promise(resolve => setTimeout(resolve, 1050)));
    assert.equal(reads, before);
    await act(async () => {
      hidden = false;
      document.dispatchEvent(new window.Event("visibilitychange"));
    });
    assert.equal(progress(), null);
    assert.equal(button().disabled, false);
    assert.equal(document.querySelector(".queue-rebuild [role=status]").textContent, "Study queue rebuilt for " + firstDay + ".");
    assert.equal(stored.size, 0);
    assert.equal(commands.length, 1);
    await act(async () => button().click());
    assert.equal(commands.length, 2);
    assert.equal(commands[1].day, nextDay);
  } finally {
    await act(async () => root?.unmount());
    if (storage) Object.defineProperty(globalThis, "sessionStorage", storage);
    else delete globalThis.sessionStorage;
    delete globalThis.IS_REACT_ACT_ENVIRONMENT;
    delete globalThis.document;
    delete globalThis.window;
  }
});

test("analysis arrow limit saves locally and survives reopening Settings", async t => {
  const { Settings, Notifications } = await loadSettings();
  const { window, document } = parseHTML("<html><body><main></main></body></html>");
  const saved = new Map();
  const storage = {
    getItem: key => saved.get(key) ?? null,
    setItem: (key, value) => saved.set(key, value),
  };
  const globals = { window, document, localStorage: storage, IS_REACT_ACT_ENVIRONMENT: true };
  const previous = Object.fromEntries(Object.keys(globals).map(key => [key, Object.getOwnPropertyDescriptor(globalThis, key)]));
  for (const [key, value] of Object.entries(globals)) Object.defineProperty(globalThis, key, { configurable: true, writable: true, value });
  t.mock.method(globalThis, "fetch", async () => Response.json({}));
  let root;
  const mount = async () => {
    root = createRoot(document.querySelector("main"));
    await act(async () => root.render(createElement(Notifications, null, createElement(Settings, {
      appearance: createAppearance(), sounds: { subscribe: () => () => {}, getEnabled: () => false },
      pieceGlide: { duration: 100 }, openingPlayback: { delay: 250 },
    }))));
  };
  const select = () => [...document.querySelectorAll("label")]
    .find(label => label.textContent.includes("Maximum analysis move arrows")).querySelector("select");
  try {
    await mount();
    assert.equal(select().value, "3");
    await act(async () => {
      [...select().options].find(option => option.value === "5").selected = true;
      select().dispatchEvent(new window.Event("change", { bubbles: true }));
    });
    assert.equal(saved.get("tempo-v2-analysis-arrow-limit"), "5");
    await act(async () => root.unmount());
    await mount();
    assert.equal(select().value, "5");
  } finally {
    await act(async () => root?.unmount());
    for (const [key, descriptor] of Object.entries(previous)) {
      if (descriptor) Object.defineProperty(globalThis, key, descriptor);
      else delete globalThis[key];
    }
  }
});

test("mounted retention Setting saves a single global percent and fences a stale client", async t => {
  const { Settings, Notifications } = await loadSettings();
  const { window, document } = parseHTML("<html><body><main id='a'></main><main id='b'></main></body></html>");
  Object.assign(globalThis, { window, document, IS_REACT_ACT_ENVIRONMENT: true });
  let saved = { dataset: "test", revision: 0, retention_percent: 97 };
  const commands = [];
  t.mock.method(globalThis, "fetch", async (path, options) => {
    if (path !== "/api/settings/learning") return Response.json({});
    if (options.method !== "POST") return Response.json(saved);
    const input = JSON.parse(options.body);
    commands.push(input);
    if (input.revision !== saved.revision) return Response.json({ code: "learning_settings_conflict", error: "Retention setting changed; reload before saving." }, { status: 409 });
    saved = { ...input, revision: saved.revision + 1 };
    return Response.json(saved);
  });
  const roots = ["a","b"].map(id => createRoot(document.getElementById(id)));
  const section = id => document.querySelector("#" + id + " [aria-labelledby='learning-settings']");
  const enter = (id, value) => act(async () => {
    const input = section(id).querySelector("input");
    input.value = value;
    input.dispatchEvent(new window.Event("input", { bubbles:true }));
  });
  const submit = id => act(async () => section(id).querySelector("form").dispatchEvent(new window.Event("submit", { bubbles:true, cancelable:true })));
  try {
    await act(async () => roots.forEach(root => root.render(createElement(Notifications, null, createElement(Settings, {
      appearance:createAppearance(), sounds:{subscribe:()=>()=>{},getEnabled:()=>false},
      pieceGlide:{duration:100},openingPlayback:{delay:250},
    }))))) ;
    assert.equal(section("a").querySelector("input").value,"97");
    await enter("a","99");
    await enter("b","95");
    await submit("a");
    assert.deepEqual(saved,{dataset:"test",revision:1,retention_percent:99});
    await submit("b");
    assert.equal(saved.retention_percent,99);
    assert.equal(commands[1].revision,0);
    assert.match(section("b").querySelector("[role=alert]").textContent,/changed/);
    assert.equal(section("b").querySelector("input").value,"95");
  } finally {
    await act(async () => roots.forEach(root => root.unmount()));
    delete globalThis.IS_REACT_ACT_ENVIRONMENT; delete globalThis.window; delete globalThis.document;
  }
});

test("mounted Settings adds, edits and removes a legal Coverage default", async t => {
  const { Settings, Notifications } = await loadSettings();
  const { window, document } = parseHTML("<html><body><main></main></body></html>");
  Object.assign(globalThis, { window, document, IS_REACT_ACT_ENVIRONMENT: true });
  const root = createRoot(document.querySelector("main"));
  const commands = [];
  t.mock.method(globalThis, "fetch", async (path, request) => {
    if (path === "/api/context") return Response.json({ dataset: "profile" });
    if (path.startsWith("/api/openings/repertoires")) return Response.json([{ id: "a", color: "white", example_line: "Aggressive" }]);
    if (path.startsWith("/api/coverage/variants/")) return Response.json({ dataset: "profile", variants: [] });
    if (path !== "/api/settings/coverage-defaults") return Response.json({});
    const change = request?.body && JSON.parse(request.body);
    if (change) commands.push(change);
    return Response.json({ dataset: "profile", revision: commands.length, rules: change?.rule ? [change.rule] : [] });
  });
  const section = () => document.querySelector('[aria-labelledby="coverage-defaults"]');
  const click = text => act(async () => [...section().querySelectorAll("button")].find(el => el.textContent === text).click());
  const type = text => act(async () => {
    const field = section().querySelector("input");
    field.value = text;
    field.dispatchEvent(new window.Event("input", { bubbles: true }));
  });
  const submit = () => act(async () => section().querySelector("form").dispatchEvent(
    new window.Event("submit", { bubbles: true, cancelable: true })));
  try {
    await act(async () => root.render(createElement(Notifications, null, createElement(Settings, {
      appearance: createAppearance(), sounds: { subscribe: () => () => {}, getEnabled: () => false },
      pieceGlide: { duration: 100 }, openingPlayback: { delay: 250 },
    }))));
    await click("Manage defaults");
    await act(async () => {
      const select = section().querySelector("select");
      select.querySelector('[value="a/white"]').selected = true;
      select.dispatchEvent(new window.Event("change", { bubbles: true }));
    });
    await type("1.e5");
    await submit();
    assert.equal(commands.length, 0);
    await type("1.e4");
    await submit();
    assert.deepEqual(commands[0], { dataset: "profile", revision: 0, index: null,
      rule: { color: "white", moves: ["e2e4"], target: "a", variant: null } });
    await click("Edit");
    await type("1. e4 c5 2.Nf3");
    await submit();
    assert.deepEqual(commands[1].rule.moves, ["e2e4", "c7c5", "g1f3"]);
    await click("Remove");
    assert.deepEqual(commands[2], { dataset: "profile", revision: 2, index: 0, rule: null });
  } finally {
    await act(async () => root.unmount());
  }
});

test("Coverage defaults clear the previous dataset before a failed settings refresh", async t => {
  const { Settings, Notifications } = await loadSettings();
  const { window, document } = parseHTML("<html><body><main></main></body></html>");
  Object.assign(globalThis, { window, document, IS_REACT_ACT_ENVIRONMENT: true });
  let hidden = false, dataset = "first", fail = false;
  Object.defineProperty(document, "hidden", { get: () => hidden });
  const root = createRoot(document.querySelector("main"));
  t.mock.method(globalThis, "fetch", async path => {
    if (path === "/api/context") return Response.json({ dataset });
    if (path.startsWith("/api/openings/repertoires")) return Response.json([{ id: "a", color: "white", example_line: dataset }]);
    if (path === "/api/settings/coverage-defaults") return fail ? new Response("", { status: 503 }) :
      Response.json({ dataset, revision: 1, rules: [{ target: "a", color: "white", moves: [dataset === "first" ? "e2e4" : "d2d4"] }] });
    return Response.json({});
  });
  const section = () => document.querySelector('[aria-labelledby="coverage-defaults"]');
  const click = text => act(async () => [...section().querySelectorAll("button")].find(el => el.textContent === text).click());
  const visibility = value => act(async () => {
    hidden = value;
    document.dispatchEvent(new window.Event("visibilitychange"));
  });
  try {
    await act(async () => root.render(createElement(Notifications, null, createElement(Settings, {
      appearance: createAppearance(), sounds: { subscribe: () => () => {}, getEnabled: () => false },
      pieceGlide: { duration: 100 }, openingPlayback: { delay: 250 },
    }))));
    await click("Manage defaults");
    assert.match(section().textContent, /1.e4 → first/);
    await visibility(true);
    dataset = "second";
    fail = true;
    await visibility(false);
    assert.doesNotMatch(section().textContent, /1.e4|first · white/);
    assert.equal(section().querySelector("form"), null);
    fail = false;
    await click("Reload defaults");
    assert.match(section().textContent, /1.d4 → second/);
  } finally { await act(async () => root.unmount()); }
});

test("mounted Settings distinguishes incomplete repertoire pages from missing defaults", async t => {
  const { Settings, Notifications } = await loadSettings();
  const { window, document } = parseHTML("<html><body><main></main></body></html>");
  Object.assign(globalThis, { window, document, IS_REACT_ACT_ENVIRONMENT: true });
  const root = createRoot(document.querySelector("main"));
  const first = Promise.withResolvers();
  const choices = Promise.withResolvers();
  let pages = 0, variants = 0;
  t.mock.method(globalThis, "fetch", async path => {
    if (path === "/api/context") return Response.json({ dataset: "profile" });
    if (path === "/api/settings/coverage-defaults") return Response.json({
      dataset: "profile", revision: 1, rules: [
        { target: "later", variant: "v42", color: "white", moves: ["e2e4"] },
        { target: "gone", color: "white", moves: ["d2d4"] },
      ],
    });
    if (path.startsWith("/api/openings/repertoires")) {
      if (++pages === 1) return first.promise;
      if (pages === 2) return new Response("", { status: 500 });
      return Response.json([{ id: "later", color: "white", example_line: "Italian" }]);
    }
    if (path.startsWith("/api/coverage/variants/")) {
      if (++variants === 1) return choices.promise;
      return Response.json({ dataset: "profile", variants: [{ id: "v42", name: "Quiet" }] });
    }
    return Response.json({});
  });
  const section = () => document.querySelector('[aria-labelledby="coverage-defaults"]');
  const click = text => act(async () => [...section().querySelectorAll("button")].find(el => el.textContent === text).click());
  const row = () => section().querySelector(".coverage-default-row").textContent;
  try {
    await act(async () => root.render(createElement(Notifications, null, createElement(Settings, {
      appearance: createAppearance(), sounds: { subscribe: () => () => {}, getEnabled: () => false },
      pieceGlide: { duration: 100 }, openingPlayback: { delay: 250 },
    }))));
    await click("Manage defaults");
    assert.doesNotMatch(row(), /unavailable/);
    await act(async () => first.resolve(Response.json(Array.from({ length: 50 }, (_, i) =>
      ({ id: "a" + i, color: "white", example_line: "Book " + i })))));
    assert.match(row(), /later.*More repertoires.*v42/);
    assert.equal(pages, 1);
    await click("More repertoires");
    assert.doesNotMatch(row(), /unavailable/);
    await click("Retry");
    assert.match(row(), /Italian.*v42/);
    assert.match(section().textContent, /1.d4 → Repertoire unavailable/);
    assert.equal(variants, 0);
    await click("Edit");
    assert.doesNotMatch(section().querySelector("form").textContent, /Variant unavailable/);
    await act(async () => choices.resolve(new Response("", { status: 500 })));
    assert.doesNotMatch(section().querySelector("form").textContent, /Variant unavailable/);
    await click("Retry variants");
    assert.match(row(), /Italian.*Quiet.*v42/);
    assert.equal(variants, 2);
    assert.equal(pages, 3);
  } finally { await act(async () => root.unmount()); }
});
