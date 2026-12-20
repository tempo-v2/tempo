import assert from "node:assert/strict";
import { createRequire } from "node:module";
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
  let release;
  let hold = true;
  let aborts = 0;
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
      queueMicrotask(() => {
        request.result = { close() {}, transaction() {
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
                if (wait && hold) { hold = false; release = execute; held.resolve(); }
                else queueMicrotask(execute);
                return request;
              }
              const match = range => [...map.values()].filter(row => cmp(row.key, range.first) >= (range.openFirst ? 1 : 0) && cmp(row.key, range.last) <= (range.openLast ? -1 : 0)).sort((a,b) => cmp(a.key,b.key));
              return {
                get: key => requestFor(() => map.get(JSON.stringify(key))?.value,
                  kind === "answer" && name === "tempo-study-answer-journal" && storeName === "metadata" && key === "tempo.pending-answer.v2"),
                getKey: key => requestFor(() => map.has(JSON.stringify(key)) ? key : undefined),
                getAll: (range, count) => requestFor(() => match(range).slice(0,count).map(row => row.value)),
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
      });
      return request;
    },
  };
  return { indexedDB, held: held.promise, release: () => release?.(), aborts: () => aborts,
    pending: () => [...index(kind === "answer" ? "tempo-study-answer-journal" : "tempo-puzzle-command-journal", "pending").values()].map(row => row.value),
    seed: (key,value) => index(kind === "answer" ? "tempo-study-answer-journal" : "tempo-puzzle-command-journal", "pending").set(JSON.stringify(key),{key,value}),
    IDBKeyRange: { bound: (first,last,openFirst,openLast) => ({first,last,openFirst,openLast}) } };
}

for (const kind of ["answer", "puzzle"]) for (const mode of ["cover", "peer"]) test(`mounted Study ${mode === "cover" ? "cancels and resumes" : "preserves a peer decision during"} ${kind} predecessor recovery`, { timeout: 10000 }, async t => {
  const dir = fileURLToPath(new URL(".", import.meta.url));
  const { outputFiles: [bundle] } = await build({ stdin: { contents: 'export { Study } from "./src/study.jsx"; export { Notifications } from "./src/notifications.jsx";', resolveDir: dir }, bundle: true, platform: "node", format: "cjs", external: ["react", "react-dom"], loader: { ".svg": "dataurl" }, write: false });
  const { document, window } = parseHTML("<html><body><main></main></body></html>");
  window.matchMedia = () => Object.assign(new window.EventTarget(), { matches: true });
  t.after(installBoardGeometry(window));
  const fixture = indexedDbFixture(kind);
  if (mode === "peer") {
    if (kind === "answer") fixture.seed(["A",18,"d2d4"], {version:1,dataset:"A",attempt:18,action:{kind:"play",move:"d2d4"}});
    else fixture.seed(["study","A","move",7,0,"d2d4"], {kind:"move",intent:{dataset:"A",play:7,step:0,played:"d2d4"}});
  }
  const local = new Map(kind === "answer" ? [["tempo.pending-answer.v2", JSON.stringify({ dataset: "A", attempt: 18, played: "e2e4" })]] : []);
  const session = new Map(kind === "puzzle" ? [["tempo.lichess.v1.study", JSON.stringify({kind:"move", intent:{dataset:"A",play:7,step:0,played:"e2e4"}})]] : []);
  const storage = map => ({ getItem: key => map.get(key) ?? null, setItem: (key,value) => map.set(key,value), removeItem: key => map.delete(key) });
  const globals = { window, document, HTMLElement: window.HTMLElement, IS_REACT_ACT_ENVIRONMENT: true,
    requestAnimationFrame: callback => setTimeout(callback,0), cancelAnimationFrame: clearTimeout,
    getComputedStyle: () => ({ getPropertyValue: () => "" }), ResizeObserver: class { observe() {} disconnect() {} },
    localStorage: storage(local), sessionStorage: storage(session), indexedDB: fixture.indexedDB, IDBKeyRange: fixture.IDBKeyRange };
  const original = Object.fromEntries(Object.keys(globals).map(key => [key,Object.getOwnPropertyDescriptor(globalThis,key)]));
  for (const [key,value] of Object.entries(globals)) Object.defineProperty(globalThis,key,{configurable:true,writable:true,value});
  const module = { exports: {} };
  new Function("require","module","exports",bundle.text)(createRequire(import.meta.url),module,module.exports);
  const { Study, Notifications } = module.exports;
  const root = createRoot(document.querySelector("main"));
  const game = new Chess();
  const card = { dataset:"A", attempt:19, kind:"tactic", activity_mode:"single_answer", color:"white", fen:game.fen(), legal:["e2e4"], result:null };
  const commands=[];
  t.mock.method(globalThis,"fetch",async (path,options) => {
    const url = new URL(path,"http://tempo.test");
    if (url.pathname === "/api/study") return Response.json(card);
    if (url.pathname === "/api/context") return Response.json({dataset:"A"});
    if (url.pathname === "/api/study/counts") return Response.json({code:"view_unavailable"},{status:503});
    if (url.pathname === "/api/study/opening-corrections") return Response.json({state:"unavailable"});
    if (["/api/study/answer", "/api/study/puzzle-move"].includes(url.pathname)) { commands.push(JSON.parse(options.body)); return Response.json({error:"retry"},{status:503}); }
    return Response.json(null);
  });
  const sounds = {play(){},cancel(){}};
  const render = overlayOpen => root.render(createElement(Notifications,null,createElement(Study,{sounds,overlayOpen})));
  const delay = ms => new Promise(resolve => setTimeout(resolve,ms));
  try {
    await act(async () => render(false));
    await act(async () => { await Promise.race([fixture.held,delay(3000).then(() => {throw new Error("migration was not held");})]); });
    if (mode === "cover") {
      await act(async () => { render(true); await delay(20); });
      assert.equal(fixture.aborts(),1,"cover aborts the journal transaction");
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
    await act(async () => root.unmount());
    for (const [key,descriptor] of Object.entries(original)) descriptor ? Object.defineProperty(globalThis,key,descriptor) : delete globalThis[key];
  }
});
