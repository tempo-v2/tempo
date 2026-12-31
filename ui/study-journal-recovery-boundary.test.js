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
import { installBoardGeometry, playBoardMove } from "./board-fixture.js";

// Transactional, asynchronous IndexedDB double. Hold the predecessor marker
// request so the mounted Study consumer can be covered before it is admitted.
function indexedDbFixture(kind, hold = true) {
  const stores = new Map();
  const held = Promise.withResolvers();
  let release, fail;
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

for (const [kind, mode] of [["answer","reauthorize-expired-opening"],["answer","reauthorize"],["answer","reauthorize-return"],["answer","reauthorize-poll"],["answer","delivery"],["answer","drag-cancel"],["answer","cover"],["answer","peer"],["answer","storage"],["answer","read-fence"],["answer","late-stale"],["answer","current-stale"],["answer","late-transient"],["answer","park-cancel"],["answer","handoff"],["answer","handoff-aba"],["answer","late-open"],["answer","note"],["puzzle","cover"],["puzzle","peer"],["puzzle","storage"]]) test(`mounted Study ${mode.startsWith("reauthorize") ? "replaces an obsolete result on " + mode : mode === "delivery" ? "holds physical background delivery during" : mode === "drag-cancel" ? "drag-cancel" : mode === "cover" ? "cancels and resumes" : mode === "peer" ? "preserves a peer decision during" : mode === "read-fence" ? "fences an obsolete held read during" : mode === "note" ? "restarts after closing a note during" : mode === "park-cancel" ? "terminates interrupted parked reconciliation during" : mode === "late-transient" ? "retries an obsolete transient failure in a fresh" : mode === "current-stale" ? "parks a current stale response during" : mode === "late-stale" ? "ignores a stale response from an obsolete" : mode === "handoff-aba" ? "fences foreground handoff failure across A to B to A during" : mode === "handoff" ? "fences an obsolete handoff cleanup during" : mode === "late-open" ? "fences a late database open during" : "surfaces storage abort during"} ${kind} predecessor recovery`, { timeout: 10000 }, async t => {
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
  const retained = mode.startsWith("reauthorize");
  const fixture = indexedDbFixture(retained || mode === "drag-cancel" ? "plain-answer" : mode === "read-fence" ? "read-answer" : mode === "park-cancel" ? "park-cancel" : (["delivery","late-stale","current-stale","late-transient"].includes(mode)) ? "plain-answer" : (mode === "handoff" || mode === "handoff-aba") ? "handoff" : mode === "late-open" ? "late-open-answer" : kind);
  if (mode === "handoff" || mode === "handoff-aba") fixture.seedMetadata(["opening-line-next-v1","A"], {dataset:"A",run:5,revision:1});
  if (mode === "park-cancel" || mode === "delivery") {
    for (const attempt of [17,18]) fixture.seed(["A",attempt,"d2d4"], {version:1,dataset:"A",attempt,action:{kind:"play",move:"d2d4"}});
  }
  if (mode === "peer" || mode === "read-fence" || mode === "late-stale" || mode === "current-stale" || mode === "late-transient") {
    if (kind === "answer") fixture.seed(["A",18,"d2d4"], {version:1,dataset:"A",attempt:18,action:{kind:"play",move:"d2d4"}});
    else fixture.seed(["study","A","move",7,0,"d2d4"], {kind:"move",intent:{dataset:"A",play:7,step:0,played:"d2d4"}});
  }
  const local = new Map(!retained && mode !== "delivery" && mode !== "drag-cancel" && kind === "answer" && mode !== "read-fence" && mode !== "late-stale" && mode !== "current-stale" && mode !== "late-transient" && mode !== "park-cancel" && mode !== "handoff" && mode !== "handoff-aba" ? [["tempo.pending-answer.v2", JSON.stringify({ dataset: "A", attempt: 18, played: "e2e4" })]] : []);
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
  const card = { dataset:"A", attempt:19, kind:"tactic", activity_mode:"single_answer", color:"white", fen:game.fen(), legal:["e2e4"], result:retained || mode === "note" ? {rating:"Again",display_move:"e2e4",answers:["e2e4"]} : null };
  const expiry = mode === "reauthorize-expired-opening";
  if (expiry) Object.assign(card, {
    kind: "opening", activity_mode: "opening_line", result: null,
    legal: game.moves({verbose:true}).map(move => move.lan),
    opening: { run: 19, revision: 6, index: 3, prompts: 6, role: "teach", phase: "prompt",
      assessment: null, feedback: null, guide: "e2e4" },
  });
  const commands=[];
  let studyReads = 0;
  const staleReply = Promise.withResolvers();
  let expire;
  if (mode === "delivery") {
    const arm = globalThis.setTimeout;
    t.mock.method(globalThis, "setTimeout", (callback, delay, ...args) => {
      if (delay === 5000) expire = () => callback(...args);
      return arm(callback, delay, ...args);
    });
  }
  t.mock.method(globalThis,"fetch",async (path,options) => {
    const url = new URL(path,"http://tempo.test");
    if (url.pathname === "/api/study") { studyReads++;
      if (retained && studyReads > 1) return {ok:true, json: () => staleReply.promise};
      return Response.json(card); }
    if (url.pathname === "/api/context") return Response.json({dataset:"A"});
    if (url.pathname === "/api/study/counts") return Response.json({code:"view_unavailable"},{status:503});
    if (url.pathname === "/api/study/opening-corrections") return Response.json({state:"unavailable"});
    if (url.pathname === "/api/study/opening-handoff") return Response.json(true);
    if (url.pathname === "/api/study/notes/19/address") return Response.json({game:"g",ply:0});
    if (url.pathname === "/api/study/notes/19") return Response.json({game:"g",ply:0,revision:0,text:""});
    if (["/api/study/answer", "/api/study/puzzle-move"].includes(url.pathname)) {
      commands.push(JSON.parse(options.body));
      if (mode === "delivery" && commands.length === 1) {
        const timeout = expire;
        return { ok: true, json: () => { queueMicrotask(timeout); return staleReply.promise; } };
      }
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
    if (retained) t.mock.timers.enable({apis:["setTimeout"]});
    await act(async () => render(false));
    if (expiry) {
      for (let i=0;i<30 && !document.body.textContent.includes("Play e4");i++) await act(async () => t.mock.timers.tick(10));
      assert.match(document.body.textContent, /Play e4 on the board/);
      for (let i=0;i<20;i++) await act(async () => t.mock.timers.tick(10));
      await act(async () => t.mock.timers.tick(5001));
      assert.equal(studyReads, 2);
      const { guide, ...line } = card.opening;
      await act(async () => staleReply.resolve({ ...card, legal: [],
        opening: { ...line, phase: "changed", role: null } }));
      assert.doesNotMatch(document.body.textContent, /Play e4 on the board/);
      assert.equal(document.querySelector('[aria-label="Interactive chessboard"][aria-disabled="false"]'), null);
      assert.deepEqual(commands, [], "Current cannot grade the expired guide");
      return;
    }
    if (retained) {
      for (let i=0;i<20 && !document.body.textContent.includes("Answer: e4");i++) await act(async () => t.mock.timers.tick(10));
      assert.match(document.body.textContent, /Answer: e4/);
      const submitted = commands.length;
      if (mode === "reauthorize-return") {
        for (const hidden of [true,false]) {
          Object.defineProperty(document,"hidden",{value:hidden,configurable:true});
          await act(async () => document.dispatchEvent(new window.Event("visibilitychange")));
          assert.doesNotMatch(document.body.textContent,/Answer: e4/);
        }
      } else if (mode === "reauthorize-poll") {
        await act(async () => t.mock.timers.tick(5001));
      } else {
        const peer = new BroadcastChannel("tempo-opening-disclosure");
        const received = new BroadcastChannel("tempo-opening-disclosure");
        try {
          await act(async () => new Promise(resolve => {
            received.onmessage = resolve;
            peer.postMessage(null);
          }));
        } finally { peer.close(); received.close(); }
        assert.doesNotMatch(document.body.textContent,/Answer: e4|Analyze on Lichess/);
      }
      await act(async () => staleReply.resolve({...card,attempt:20,result:null}));
      assert.doesNotMatch(document.body.textContent,/Answer: e4/);
      assert.match(document.body.textContent,/Reveal answer/);
      assert.equal(studyReads,2);
      assert.equal(commands.length, submitted);
      return;
    }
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
    if (mode === "delivery") {
      const retry = () => [...document.querySelectorAll("button")].find(b => b.textContent === "Retry saved command");
      for (let poll = 0; poll < 50 && !retry(); poll++) await act(async () => { await delay(10); });
      assert.ok(retry(), "an uncertain command offers explicit retry");
      assert.deepEqual(commands.map(c => c.attempt), [17], "second saved command overlapped a held decoder");
      assert.equal(fixture.pending().length, 2);
      assert.ok(document.querySelector('[aria-label="Interactive chessboard"][aria-disabled="false"]'));
      await act(async () => retry().click());
      assert.equal(commands.length, 1);
      await act(async () => staleReply.resolve(null));
      await act(async () => retry().click());
      for (let poll = 0; poll < 50 && commands.length < 3; poll++) await act(async () => { await delay(10); });
      assert.deepEqual(commands.map(c => c.attempt), [17,17,18]);
      assert.equal(fixture.pending().length, 2, "transient failures keep the original commands");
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

async function mountStudyFixture(t, puzzle) {
  const fixture = indexedDbFixture(puzzle ? "puzzle" : "answer", false);
  const { document, window } = parseHTML("<html><body><main></main></body></html>");
  window.matchMedia = () => Object.assign(new window.EventTarget(), { matches: true });
  t.after(installBoardGeometry(window));
  const saved = new Map();
  const storage = { getItem: key => saved.get(key) ?? null, setItem: (key,value) => saved.set(key,value),
    removeItem: key => saved.delete(key) };
  const globals = { window, document, HTMLElement: window.HTMLElement, IS_REACT_ACT_ENVIRONMENT: true,
    requestAnimationFrame: callback => setTimeout(callback,0), cancelAnimationFrame: clearTimeout,
    getComputedStyle: () => ({ getPropertyValue: () => "" }), ResizeObserver: class { observe() {} disconnect() {} },
    localStorage: storage, sessionStorage: storage, indexedDB: fixture.indexedDB, IDBKeyRange: fixture.IDBKeyRange };
  for (const [key,value] of Object.entries(globals)) {
    const previous = Object.getOwnPropertyDescriptor(globalThis,key);
    Object.defineProperty(globalThis,key,{configurable:true,writable:true,value});
    t.after(() => previous ? Object.defineProperty(globalThis,key,previous) : delete globalThis[key]);
  }
  const { outputFiles: [bundle] } = await build({ stdin: {
    contents: 'export { Study } from "./src/study.jsx"; export { Notifications, ToastOutlet } from "./src/notifications.jsx";',
    resolveDir: fileURLToPath(new URL(".", import.meta.url)) }, bundle: true, platform: "node", format: "cjs",
    external: ["react", "react-dom"], loader: { ".svg": "dataurl" }, write: false });
  const module = { exports: {} };
  new Function("require","module","exports",bundle.text)(createRequire(import.meta.url),module,module.exports);
  const { Study, Notifications, ToastOutlet } = module.exports;
  const root = createRoot(document.querySelector("main"));
  return { fixture, saved, document, window, root, Study, Notifications, ToastOutlet };
}

for (const endpoint of ["answer", "puzzle-move", "answer-correction", "puzzle-correction"]) {
  test(`mounted Study accepted ${endpoint} retries only Current after an addressed receipt`, async t => {
    const puzzle = endpoint.startsWith("puzzle");
    const correction = endpoint.endsWith("correction");
    const { fixture, saved, document, window, root, Study, Notifications } = await mountStudyFixture(t, puzzle);
    const game = new Chess();
    const fen = game.fen(), dataset = "A", played = "e2e4", attempt = 19, play = 7;
    const address = correction ? {activity:puzzle ? play : attempt, step:0} : puzzle ? {play, step:0} : {attempt};
    const card = { dataset, attempt, kind:"tactic", activity_mode:"single_answer", color:"white", fen, legal:[played], result:null };
    const guide = {step:0,fen,guide:played,last_move:null};
    const active = puzzle ? {...card, activity_mode:"full_line", puzzle:{dataset, play, puzzle:"test", mode:"study",
      color:"white", fen, step:0, last_move:null, legal:game.moves({verbose:true}).map(move => move.lan),
      solution:null, result:null, ...correction && {legal:[], result:{rating:"Again"}, correction:guide,
        solution:{fen,moves:[played]}}}} : correction ? {...card, result:{rating:"Again", display_move:played,
          answers:[played], correction:guide}} : card;
    let reads, commands, title, reports;
    t.mock.method(globalThis,"fetch",async (path,options) => {
      if (path === "/api/study") {
        reads++;
        if (reads === 2) return Response.json({error:"Interrupted Current"}, {status:500});
        return Response.json(reads === 1 ? {...active,feedback_title:title} : {...card,dataset:"B",attempt:20});
      }
      if (path === "/api/context") return Response.json({dataset});
      if (path.startsWith("/api/tactics/plays/")) reports++;
      if (!options?.body) return Response.json(null);
      commands.push([path,JSON.parse(options.body)]);
      if (title === "Background") return Response.json({dataset,accepted:true,code:"opening_answer_withheld",
        ...puzzle ? {play:6,step:0} : {attempt:18}});
      const wrong = title === "Mate" ? {dataset:"B"} : title === "Changed" ?
        correction ? {activity:99} : puzzle ? {play:99} : {attempt:99} : {step:2,attempt:99};
      return Response.json({dataset,...address,accepted:true,code:title ? "opening_answer_withheld" : "view_unavailable",
        ...commands.length === 1 && wrong});
    });
    const board = () => document.querySelector('[aria-label="Interactive chessboard"]');
    const retry = () => [...document.querySelectorAll("button")].find(button => /^Retry( correction)?$/.test(button.textContent));
    const until = async predicate => {
      for (let n=0;n<150 && !predicate();n++) await act(() => new Promise(resolve => setTimeout(resolve,10)));
      assert.ok(predicate(), document.body.textContent);
    };
    try {
      const render = () => act(async () => root.render(createElement(Notifications,null,
        createElement(Study,{key:String(title),sounds:{play(){},cancel(){}}}))));
      for (title of ["Mate", "Changed", undefined, ...(correction ? [] : ["Startup"])]) {
        reads = reports = 0;
        commands = [];
        const startup = title === "Startup";
        if (startup) {
          if (puzzle) saved.set("tempo.lichess.v1.study", JSON.stringify({kind:"move",intent:{dataset,play,step:0,played}}));
          else saved.set("tempo.pending-answer.v2", JSON.stringify({dataset,attempt,played}));
        }
        await render();
        if (!startup) {
          await until(() => board()?.getAttribute("aria-disabled") === "false");
          await act(async () => playBoardMove(window,board(),played));
        }
        await until(retry);
        assert.equal(reads,1,"a mismatched receipt cannot acknowledge the command");
        if (!correction) assert.equal(fixture.pending().length,1);
        await act(async () => retry().click());
        await until(() => reads === 2 && retry());
        assert.equal(board(),null,"accepted replay hides the old exercise even when Current fails");
        assert.deepEqual(fixture.pending(),[]);
        await act(async () => retry().click());
        await until(() => reads === 3 && board()?.getAttribute("aria-disabled") === "false");
        assert.equal(reports,0);
        assert.deepEqual(commands,Array(2).fill(["/api/study/" + endpoint,{dataset,...address,played}]));
      }
      if (!correction) {
        title = "Background";
        reads = reports = 0;
        commands = [];
        for (const profile of ["A","other"]) {
          if (puzzle) fixture.seed(["study",profile,"move",6,0,"reveal"],
            {kind:"move",intent:{dataset:profile,play:6,step:0,played:null}});
          else fixture.seed([profile,18,"reveal"], {version:1,dataset:profile,attempt:18,action:{kind:"reveal"}});
        }
        await render();
        await until(() => fixture.pending().length === 1 && board()?.getAttribute("aria-disabled") === "false");
        assert.equal((fixture.pending()[0].intent ?? fixture.pending()[0]).dataset,"other");
        assert.equal(reads,1,"a background receipt leaves the unrelated current card alone");
        assert.equal(reports,0);
        assert.deepEqual(commands,[["/api/study/" + endpoint,{dataset,played:null,...puzzle ? {play:6,step:0} : {attempt:18}}]]);
      }
    } finally { await act(async () => root.unmount()); }
  });
}

for (const scenario of ["payoff Next", "payoff peer", "reveal peer", "reveal hide", "reveal current"]) {
  test("full-line Study feedback permission during " + scenario, async t => {
    const { fixture, saved, document, window, root, Study, Notifications, ToastOutlet } = await mountStudyFixture(t, true);
    const dataset = "A", fen = "r2qr1k1/ppp2p1p/6p1/5b2/2PN4/PQ6/1P2P1PP/R1B1KB1R b KQ - 0 15";
    const game = new Chess(fen);
    const legal = game.moves({verbose:true}).map(move => move.lan);
    const blind = { dataset, attempt:24, kind:"tactic", activity_mode:"single_answer",
      color:"black", fen, legal, result:null };
    const puzzle = { dataset, play:7, puzzle:"test", mode:"study", color:"black", fen, legal,
      step:0, last_move:null, result:null, solution:null };
    const solution = {fen,moves:["d8d4"]};
    const solved = scenario.startsWith("payoff");
    game.move("Qxd4");
    const issued = { ...blind, attempt:23, activity_mode:"full_line", puzzle:solved ? {
      ...puzzle, step:1, fen:game.fen(), last_move:"d8d4", legal:[], result:{rating:"Good"}, solution, payoff:true,
    } : puzzle };
    const revealed = {...puzzle, before_fen:fen, legal:[], result:{rating:"Again"}, solution, payoff:true};
    const held = Promise.withResolvers(), current = Promise.withResolvers();
    const cues = [], commands = [];
    let reads = 0;
    t.mock.method(globalThis,"fetch",async (path,options) => {
      const url = new URL(path,"http://tempo.test");
      if (url.pathname === "/api/context") return Response.json({dataset});
      if (url.pathname === "/api/study") return ++reads === 1 ? Response.json(issued) : {ok:true,json:() => current.promise};
      if (url.pathname === "/api/study/counts") return Response.json(null,{status:503});
      if (url.pathname === "/api/study/opening-corrections") return Response.json({state:"unavailable"});
      if (url.pathname === "/api/study/next" || url.pathname === "/api/study/puzzle-move") {
        commands.push([url.pathname,JSON.parse(options.body)]);
        return {ok:true,json:() => held.promise};
      }
      return Response.json(null);
    });
    const reveal = () => [...document.querySelectorAll("button")].find(button => button.textContent === "Reveal answer");
    const tick = async () => { await act(async () => t.mock.timers.tick(10)); };
    const until = async fn => {
      for (let i=0; i<220 && !fn(); i++) await tick();
      assert.ok(fn(), document.body.textContent);
    };
    const sounds = {play(cue){ cues.push(cue); },cancel(){}};
    try {
      t.mock.timers.enable({apis:["setTimeout"]});
      await act(async () => root.render(createElement(Notifications,null,
        createElement(Study,{sounds}),createElement(ToastOutlet,{surface:"page"}))));
      if (solved) {
        await until(() => document.body.textContent.includes("Qxd4 takes a knight."));
      } else {
        await until(() => reveal() && !reveal().disabled);
        await act(async () => reveal().click());
      }
      await until(() => commands.length);
      const expected = solved ? ["/api/study/next",{after:23,dataset}] :
        ["/api/study/puzzle-move",{dataset,play:7,step:0,played:null}];
      assert.deepEqual(commands,[expected]);
      if (scenario.endsWith("peer")) {
        const peer = new BroadcastChannel("tempo-opening-disclosure");
        const received = new BroadcastChannel("tempo-opening-disclosure");
        try {
          await act(async () => new Promise(resolve => {
            received.onmessage = resolve;
            peer.postMessage(null);
          }));
        } finally { peer.close(); received.close(); }
        assert.doesNotMatch(document.body.textContent,/Qxd4/);
      } else if (scenario.endsWith("hide")) {
        Object.defineProperty(document,"hidden",{value:true,configurable:true});
        await act(async () => document.dispatchEvent(new window.Event("visibilitychange")));
      }
      await act(async () => held.resolve(solved ? blind : revealed));
      for (let i=0; i<25; i++) await tick();
      assert.equal(fixture.pending().length,0);
      if (scenario === "reveal current") {
        assert.deepEqual(cues,["capture"]);
        assert.match(document.body.textContent,/Qxd4/);
      } else {
        assert.doesNotMatch(document.body.textContent,/Qxd4/);
        assert.deepEqual(cues,[]);
        if (!solved) {
          if (document.hidden) {
            Object.defineProperty(document,"hidden",{value:false,configurable:true});
            await act(async () => document.dispatchEvent(new window.Event("visibilitychange")));
          }
          await until(() => reads > 1);
          await act(async () => current.resolve(blind));
        }
        await until(() => reveal() && !reveal().disabled);
        assert.doesNotMatch(document.body.textContent,/Qxd4/);
      }
      assert.deepEqual(commands,[expected]);
    } finally {
      held.resolve(null);
      current.resolve(null);
      await act(async () => root.unmount());
    }
  });
}
