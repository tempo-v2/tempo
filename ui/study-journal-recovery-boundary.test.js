import assert from "node:assert/strict";
import { createRequire } from "node:module";
import { readFileSync } from "node:fs";
import { fileURLToPath } from "node:url";
import { test } from "node:test";
import { build } from "esbuild";
import { parseHTML } from "linkedom";
import { Chess } from "chess.js";
import { act, createElement } from "react";
import { createRoot } from "react-dom/client";
import { installBoardGeometry } from "./board-fixture.js";

// Transactional, asynchronous IndexedDB double. Hold the predecessor marker
// request so the mounted Study consumer can be covered before it is admitted.
function indexedDbFixture(kind) {
  const stores = new Map();
  const held = Promise.withResolvers();
  let release, fail;
  let hold = true;
  let heldCount = 0;
  let openArmed = false;
  const releases = [];
  let aborts = 0;
  let exactReads = 0, handoffReads = 0;
  const index = (db, store) => {
    const id = db + "/" + store;
    if (!stores.has(id)) stores.set(id, new Map());
    return stores.get(id);
  };
  const cmp = (a, b) => {
    if (!Array.isArray(a) || !Array.isArray(b)) return a === b ? 0 : JSON.stringify(a) < JSON.stringify(b) ? -1 : 1;
    for (let i = 0; i < Math.min(a.length, b.length); i++) {
      if (JSON.stringify(a[i]) === JSON.stringify(b[i])) continue;
      if (Array.isArray(a[i])) return 1;
      if (Array.isArray(b[i])) return -1;
      return a[i] < b[i] ? -1 : 1;
    }
    return a.length - b.length;
  };
  const indexedDB = {
    cmp,
    open(name) {
      const request = {};
      const finishOpen = () => {
        request.result = { close() {}, transaction(_stores, mode) {
          let pending = 0, canceled = false, completeTimer;
          const writes = [];
          const tx = {
            abort() {
              if (canceled) return;
              canceled = true; aborts++; clearTimeout(completeTimer);
              queueMicrotask(() => tx.onabort?.());
            },
            objectStore(storeName) {
              const map = index(name, storeName);
              function requestFor(fn, wait = false) {
                const request = {};
                pending++;
                const execute = () => {
                  if (canceled) return;
                  request.result = fn();
                  request.onsuccess?.();
                  pending--;
                  clearTimeout(completeTimer);
                  completeTimer = setTimeout(() => {
                    if (canceled || pending) return;
                    for (const write of writes) write();
                    tx.oncomplete?.();
                  }, 0);
                };
                if (wait && hold) {
                  hold = false; release = execute; heldCount++; releases.push(execute);
                  fail = () => { canceled = true; tx.error = new DOMException("Storage aborted.", "AbortError"); queueMicrotask(() => tx.onabort?.()); };
                  held.resolve();
                }
                else queueMicrotask(execute);
                return request;
              }
              const match = range => [...map.values()].filter(row => cmp(row.key, range.first) >= (range.openFirst ? 1 : 0) && cmp(row.key, range.last) <= (range.openLast ? -1 : 0)).sort((a,b) => cmp(a.key,b.key));
              return {
                get: key => {
                  if (name === "tempo-study-answer-journal" && storeName === "metadata" && Array.isArray(key) && key[0] === "opening-line-next-v1") handoffReads++;
                  return requestFor(() => map.get(JSON.stringify(key))?.value,
                  (kind === "answer" && name === "tempo-study-answer-journal" && storeName === "metadata" && key === "tempo.pending-answer.v2") ||
                  (kind === "handoff" && mode === "readwrite" && name === "tempo-study-answer-journal" && storeName === "metadata" && Array.isArray(key) && key[0] === "opening-line-next-v1"));
                },
                getKey: key => requestFor(() => map.has(JSON.stringify(key)) ? key : undefined,
                  kind === "park-cancel" && name === "tempo-study-answer-journal" && storeName === "pending" && ++exactReads === 2),
                getAll: (range, count) => requestFor(() => match(range).slice(0,count).map(row => row.value), kind === "read-answer" && name === "tempo-study-answer-journal" && storeName === "pending" && range.first.length === 1),
                getAllKeys: (range, count) => requestFor(() => match(range).slice(0,count).map(row => row.key), kind === "puzzle" && name === "tempo-puzzle-command-journal" && storeName === "pending"),
                put: (value, key) => requestFor(() => { writes.push(() => map.set(JSON.stringify(key), {key,value})); }),
                add: (value, key) => requestFor(() => { writes.push(() => map.set(JSON.stringify(key), {key,value})); }),
                delete: key => requestFor(() => { writes.push(() => map.delete(JSON.stringify(key))); }),
              };
            },
          };
          return tx;
        } };
        request.onsuccess?.();
      };
      if (kind === "late-open-answer" && name === "tempo-study-answer-journal" && openArmed && hold) {
        hold = false; heldCount++; releases.push(finishOpen); held.resolve();
      } else queueMicrotask(finishOpen);
      return request;
    },
  };
  return { indexedDB, held: held.promise, isHeld: () => heldCount > 0, heldCount: () => heldCount, pauseNext: () => { hold = true; }, armOpen: () => { openArmed = true; }, release: (number = 1) => releases[number - 1]?.(), fail: () => fail?.(), aborts: () => aborts, handoffReads: () => handoffReads,
    pending: () => [...index(kind !== "puzzle" ? "tempo-study-answer-journal" : "tempo-puzzle-command-journal", "pending").values()].map(row => row.value),
    seed: (key,value) => index(kind !== "puzzle" ? "tempo-study-answer-journal" : "tempo-puzzle-command-journal", "pending").set(JSON.stringify(key),{key,value}),
    seedMetadata: (key,value) => index("tempo-study-answer-journal", "metadata").set(JSON.stringify(key),{key,value}),
    IDBKeyRange: { bound: (first,last,openFirst,openLast) => ({first,last,openFirst,openLast}) } };
}

for (const [kind, mode] of [["answer","drag-cancel"],["answer","cover"],["answer","peer"],["answer","storage"],["answer","read-fence"],["answer","late-stale"],["answer","current-stale"],["answer","late-transient"],["answer","park-cancel"],["answer","handoff"],["answer","handoff-aba"],["answer","late-open"],["answer","note"],["puzzle","cover"],["puzzle","peer"],["puzzle","storage"]]) test(`mounted Study ${mode === "drag-cancel" ? "drag-cancel" : mode === "cover" ? "cancels and resumes" : mode === "peer" ? "preserves a peer decision during" : mode === "read-fence" ? "fences an obsolete held read during" : mode === "note" ? "restarts after closing a note during" : mode === "park-cancel" ? "terminates interrupted parked reconciliation during" : mode === "late-transient" ? "retries an obsolete transient failure in a fresh" : mode === "current-stale" ? "parks a current stale response during" : mode === "late-stale" ? "ignores a stale response from an obsolete" : mode === "handoff-aba" ? "fences foreground handoff failure across A to B to A during" : mode === "handoff" ? "fences an obsolete handoff cleanup during" : mode === "late-open" ? "fences a late database open during" : "surfaces storage abort during"} ${kind} predecessor recovery`, { timeout: 10000 }, async t => {
  const dir = fileURLToPath(new URL(".", import.meta.url));
  const { outputFiles: [bundle] } = await build({ stdin: { contents: 'export { Study } from "./src/study.jsx"; export { Notifications } from "./src/notifications.jsx";', resolveDir: dir }, bundle: true, platform: "node", format: "cjs", external: ["react", "react-dom"], loader: { ".svg": "dataurl" }, write: false,
    plugins: mode !== "handoff-aba" ? [] : [{ name: "mounted Study scope observation", setup(builder) {
      builder.onLoad({filter:/\/src\/study\.jsx$/}, args => {
        const text = readFileSync(args.path,"utf8");
        const marker = '  const resumeQueuedNext = useEffectEvent(';
        assert.ok(text.includes(marker));
        return {contents:text.replace(marker, '  globalThis.__studyFence = { set: setDataset, clean: cleanHandoff, failed: () => recoveryCursors.current.failedLeave };\n' + marker), loader:"jsx", resolveDir:dir + "/src"};
      });
    }}] });
  const { document, window } = parseHTML("<html><body><main></main></body></html>");
  window.matchMedia = () => Object.assign(new window.EventTarget(), { matches: true });
  window.HTMLElement.prototype.showModal = function () { this.setAttribute("open", ""); };
  window.HTMLElement.prototype.close = function () { this.removeAttribute("open"); };
  t.after(installBoardGeometry(window));
  const fixture = indexedDbFixture(mode === "drag-cancel" ? "plain-answer" : mode === "read-fence" ? "read-answer" : mode === "park-cancel" ? "park-cancel" : (["late-stale","current-stale","late-transient"].includes(mode)) ? "plain-answer" : (mode === "handoff" || mode === "handoff-aba") ? "handoff" : mode === "late-open" ? "late-open-answer" : kind);
  if (mode === "handoff" || mode === "handoff-aba") fixture.seedMetadata(["opening-line-next-v1","A"], {dataset:"A",run:5,revision:1});
  if (mode === "park-cancel") {
    for (const attempt of [17,18]) fixture.seed(["A",attempt,"d2d4"], {version:1,dataset:"A",attempt,action:{kind:"play",move:"d2d4"}});
  }
  if (mode === "peer" || mode === "read-fence" || mode === "late-stale" || mode === "current-stale" || mode === "late-transient") {
    if (kind === "answer") fixture.seed(["A",18,"d2d4"], {version:1,dataset:"A",attempt:18,action:{kind:"play",move:"d2d4"}});
    else fixture.seed(["study","A","move",7,0,"d2d4"], {kind:"move",intent:{dataset:"A",play:7,step:0,played:"d2d4"}});
  }
  const local = new Map(mode !== "drag-cancel" && kind === "answer" && mode !== "read-fence" && mode !== "late-stale" && mode !== "current-stale" && mode !== "late-transient" && mode !== "park-cancel" && mode !== "handoff" && mode !== "handoff-aba" ? [["tempo.pending-answer.v2", JSON.stringify({ dataset: "A", attempt: 18, played: "e2e4" })]] : []);
  const session = new Map(kind === "puzzle" ? [["tempo.lichess.v1.study", JSON.stringify({kind:"move", intent:{dataset:"A",play:7,step:0,played:"e2e4"}})]] : []);
  let legacyReads = 0;
  const storage = map => ({ getItem: key => {
    if (mode === "late-open" && map === local && key === "tempo.pending-answer.v2" && ++legacyReads === 2) fixture.armOpen();
    return map.get(key) ?? null;
  }, setItem: (key,value) => map.set(key,value), removeItem: key => map.delete(key) });
  const globals = { window, document, HTMLElement: window.HTMLElement, IS_REACT_ACT_ENVIRONMENT: true,
    requestAnimationFrame: callback => setTimeout(callback,0), cancelAnimationFrame: clearTimeout,
    getComputedStyle: () => ({ getPropertyValue: () => "" }), ResizeObserver: class { observe() {} disconnect() {} },
    localStorage: storage(local), sessionStorage: storage(session), indexedDB: fixture.indexedDB, IDBKeyRange: fixture.IDBKeyRange, __studyFence: null };
  const original = Object.fromEntries(Object.keys(globals).map(key => [key,Object.getOwnPropertyDescriptor(globalThis,key)]));
  for (const [key,value] of Object.entries(globals)) Object.defineProperty(globalThis,key,{configurable:true,writable:true,value});
  const module = { exports: {} };
  new Function("require","module","exports",bundle.text)(createRequire(import.meta.url),module,module.exports);
  const { Study, Notifications } = module.exports;
  const root = createRoot(document.querySelector("main"));
  const game = new Chess();
  const card = { dataset:"A", attempt:19, kind:"tactic", activity_mode:"single_answer", color:"white", fen:game.fen(), legal:["e2e4"], result:mode === "note" ? {rating:"Again",display_move:"e2e4",answers:["e2e4"]} : null };
  const commands=[];
  let studyReads = 0;
  const staleReply = Promise.withResolvers();
  t.mock.method(globalThis,"fetch",async (path,options) => {
    const url = new URL(path,"http://tempo.test");
    if (url.pathname === "/api/study") { studyReads++; return Response.json(card); }
    if (url.pathname === "/api/context") return Response.json({dataset:"A"});
    if (url.pathname === "/api/study/counts") return Response.json({code:"view_unavailable"},{status:503});
    if (url.pathname === "/api/study/opening-corrections") return Response.json({state:"unavailable"});
    if (url.pathname === "/api/study/opening-handoff") return Response.json(true);
    if (url.pathname === "/api/study/notes/19/address") return Response.json({game:"g",ply:0});
    if (url.pathname === "/api/study/notes/19") return Response.json({game:"g",ply:0,revision:0,text:""});
    if (["/api/study/answer", "/api/study/puzzle-move"].includes(url.pathname)) {
      commands.push(JSON.parse(options.body));
      if (mode === "current-stale") return commands.length <= 5 ? Response.json({code:"stale_dataset"},{status:409}) : Response.json({error:"retry"},{status:503});
      if (["late-stale","late-transient"].includes(mode) && commands.length === 1) { await staleReply.promise; return mode === "late-stale" ? Response.json({code:"stale_dataset"},{status:409}) : Response.json({error:"retry"},{status:503}); }
      return Response.json({error:"retry"},{status:503});
    }
    return Response.json(null);
  });
  const sounds = {play(){},cancel(){}};
  const render = overlayOpen => root.render(createElement(Notifications,null,createElement(Study,{sounds,overlayOpen})));
  const delay = ms => new Promise(resolve => setTimeout(resolve,ms));
  try {
    await act(async () => render(false));
    if (mode === "drag-cancel") {
      for (let poll = 0; poll < 30 && !document.querySelector('[aria-label="Interactive chessboard"][aria-disabled="false"] cg-board'); poll++) await act(async () => { await delay(20); });
      const board = document.querySelector('[aria-label="Interactive chessboard"][aria-disabled="false"] cg-board');
      assert.ok(board);
      const mouse = (type, x, y, button, buttons) => {
        const event = new window.Event(type, { bubbles: true, cancelable: true });
        Object.assign(event, { isTrusted: true, clientX: x, clientY: y, button, buttons });
        board.dispatchEvent(event);
      };
      await act(async () => {
        mouse('mousedown', 225, 325, 0, 1);
        mouse('mousemove', 225, 225, 0, 1);
        await delay(30);
        assert.ok(board.querySelector('piece.dragging'), 'the piece is actually held before cancellation');
        mouse('mousedown', 225, 225, 2, 3);
        mouse('mouseup', 225, 225, 2, 1);
        mouse('mouseup', 225, 225, 0, 0);
        await delay(100);
      });
      assert.deepEqual(commands, [], 'cancellation sends no Study command');
      assert.deepEqual(fixture.pending(), [], 'cancellation creates no pending journal entry');
      await act(async () => {
        mouse('mousedown', 225, 325, 0, 1);
        mouse('mousemove', 225, 225, 0, 1);
        mouse('mouseup', 225, 225, 0, 0);
        await delay(100);
      });
      assert.equal(commands.length, 1, 'a fresh drag reaches the usual Study command');
      assert.equal(fixture.pending().length, 1, 'the ordinary command is journaled');
      return;
    }
    if (mode === "current-stale") {
      for (let poll = 0; poll < 30 && !commands.length; poll++) await act(async () => { await delay(20); });
      await act(async () => { await delay(250); });
      assert.equal(commands.length,1,"current stale response stays parked until deliberate retry");
      assert.equal(studyReads,2,"stale response triggers only one Current refresh");
      await act(async () => window.dispatchEvent(new window.Event("focus")));
      await act(async () => { await delay(100); });
      assert.equal(commands.length,1,"focus does not retry the parked command");
      assert.equal(fixture.pending().length,1,"the exact command remains durable");
      return;
    }
    if (mode === "late-stale" || mode === "late-transient") {
      // Let React flush each commit while waiting for the original delivery to start.
      for (let poll = 0; poll < 100 && commands.length === 0; poll++) {
        await act(async () => { await delay(20); });
      }
      assert.equal(commands.length, 1, "exactly one original delivery must be held");
      await act(async () => render(true));
      await act(async () => render(false));
      staleReply.resolve();
      await act(async () => { await delay(150); });
      assert.equal(studyReads,1,"obsolete stale response must not invalidate and reload the newer view");
      assert.equal(commands.length,2,"fresh pass retries the same retained command");
      assert.deepEqual(commands[1],commands[0]);
      if (mode === "late-transient") {
        await act(async () => { await delay(100); });
        assert.equal(commands.length,2,"a current failure remains parked until deliberate retry");
        assert.match(document.body.textContent,/A saved Study command is still pending/);
      }
      return;
    }
    for (let poll = 0; poll < 60 && !fixture.isHeld(); poll++) {
      await act(async () => { await delay(30); });
      if (!fixture.isHeld()) await act(async () => window.dispatchEvent(new window.Event("focus")));
    }
    assert.ok(fixture.isHeld(), "migration was not held");
    if (mode === "park-cancel") {
      assert.equal(commands.length,2,"both uncertain commands were attempted once");
      await act(async () => render(true));
      await act(async () => render(false));
      fixture.release();
      await act(async () => { await delay(120); });
      const first = fixture.handoffReads();
      await act(async () => { await delay(120); });
      assert.equal(fixture.handoffReads(),first,"completed reconciliation must not repeatedly read handoff metadata");
      assert.equal(commands.length,2,"parked failures must not be retried without instruction");
      return;
    }
    if (mode === "handoff-aba") {
      fixture.pauseNext();
      let foreground;
      await act(async () => { foreground = globalThis.__studyFence.clean({dataset:"A",run:5,revision:1}); await delay(30); });
      assert.equal(fixture.heldCount(),2,"foreground cleanup is held");
      await act(async () => globalThis.__studyFence.set("B"));
      await act(async () => globalThis.__studyFence.set("A"));
      fixture.fail();
      await act(async () => { await foreground; });
      assert.equal(globalThis.__studyFence.failed(),undefined,"old A cleanup cannot publish failure into a new A scope");
      fixture.release(1);
      return;
    }
    if (mode === "handoff") {
      await act(async () => render(true));
      await act(async () => render(false));
      fixture.pauseNext();
      fixture.fail();
      await act(async () => { await delay(30); });
      assert.doesNotMatch(document.body.textContent,/A saved Study command is still pending/,"obsolete cleanup failure must not affect the new pass");
      for (let poll = 0; poll < 60 && fixture.heldCount() < 2; poll++) await act(async () => { await delay(30); });
      assert.equal(fixture.heldCount(),2,"fresh pass retries the retained handoff cleanup");
      fixture.release(2);
      await act(async () => { await delay(50); });
      return;
    }
    if (mode === "note") {
      const noteButton = () => [...document.querySelectorAll("button")].find(button => button.textContent === "Add note");
      for (let poll = 0; poll < 60 && !noteButton(); poll++) await act(async () => { await delay(20); });
      assert.ok(noteButton(), "settled tactic exposes its note");
      await act(async () => noteButton().click());
      assert.ok(document.querySelector('dialog[aria-label="Position note"]'), "note is open");
      assert.equal(fixture.aborts(), 1, "opening the note cancels in-flight recovery");
      fixture.release();
      await act(async () => { await delay(30); });
      assert.deepEqual(commands, []);
      const close = [...document.querySelectorAll('dialog button')].find(button => button.textContent === "Close");
      assert.ok(close);
      await act(async () => close.click());
      await act(async () => { await delay(150); });
      assert.deepEqual(commands,[{dataset:"A",attempt:18,played:"e2e4"}],"closing the note restarts retained recovery");
      return;
    }
    if (mode === "read-fence") {
      await act(async () => render(true));
      await act(async () => render(false));
      fixture.pauseNext();
      fixture.release(1);
      for (let poll = 0; poll < 60 && fixture.heldCount() < 2; poll++) await act(async () => { await delay(30); });
      assert.equal(fixture.heldCount(), 2, "fresh recovery pass performs its own read");
      assert.deepEqual(commands, [], "obsolete read must not dispatch after the view returns");
      fixture.release(2);
      await act(async () => { await delay(100); });
      assert.deepEqual(commands,[{dataset:"A",attempt:18,played:"d2d4"}],"fresh pass delivers retained decision");
      return;
    }
    if (mode === "storage") {
      await act(async () => { fixture.fail(); await delay(80); });
      assert.match(document.body.textContent, /A saved Study command is still pending/, "storage abort must remain visible for retry");
      assert.deepEqual(commands, [], "failed storage admission cannot send a command");
      return;
    }
    if (mode === "cover" || mode === "late-open") {
      await act(async () => { render(true); await delay(20); });
      assert.equal(fixture.aborts(),mode === "late-open" ? 0 : 1,mode === "late-open" ? "database open has no transaction to abort" : "cover aborts the journal transaction");
      fixture.release();
      await act(async () => { await delay(30); });
      assert.deepEqual(fixture.pending(),[],"canceled import commits no pending intent");
      assert.deepEqual(commands,[],"canceled import sends no command");
      await act(async () => render(false));
      await act(async () => { await delay(150); });
    } else {
      fixture.release();
      await act(async () => { await delay(150); });
    }
    const played = mode === "peer" ? "d2d4" : "e2e4";
    const expected = kind === "answer" ? {dataset:"A",attempt:18,played} : {dataset:"A",play:7,step:0,played};
    assert.deepEqual(commands,[expected],"recovery sends the exact accepted decision");
    assert.equal(fixture.pending().length,1,"uncertain delivery remains durable");
    if (mode === "peer" && kind === "puzzle") assert.ok(session.has("tempo.lichess.v1.study"), "conflicting legacy move is retained");
  } finally {
    staleReply.resolve();
    await act(async () => root.unmount());
    for (const [key,descriptor] of Object.entries(original)) descriptor ? Object.defineProperty(globalThis,key,descriptor) : delete globalThis[key];
  }
});
