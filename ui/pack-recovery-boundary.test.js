import assert from "node:assert/strict";
import { createRequire } from "node:module";
import { test } from "node:test";
import { fileURLToPath } from "node:url";
import { build } from "esbuild";
import { parseHTML } from "linkedom";
import { act, createElement } from "react";
import { createRoot } from "react-dom/client";
import { Chess } from "chess.js";
import { installBoardGeometry } from "./board-fixture.js";

function puzzleJournal(initial, holdFirstScan = false, holdFirstKey = false, holdFirstImport = false) {
  const held = Promise.withResolvers();
  let release, fail;
  let hold = holdFirstScan || holdFirstKey || holdFirstImport;
  const entries = new Map();
  for (const [key, command] of initial) entries.set(JSON.stringify(key), { key, command });
  function compare(left, right) {
    for (let i = 0; i < Math.min(left.length, right.length); i++) {
      if (left[i] === right[i]) continue;
      if (Array.isArray(left[i])) return 1;
      if (Array.isArray(right[i])) return -1;
      return left[i] < right[i] ? -1 : 1;
    }
    return left.length - right.length;
  }
  const IDBKeyRange = { bound: (first, last, openFirst, openLast) => ({ first, last, openFirst, openLast }) };
  const indexedDB = {
    cmp: compare,
    open() {
      const request = { result: {
        close() {},
        transaction() {
          const tx = { objectStore() { return store; } };
          let pending = 0;
          function call(run, kind = "other") {
            const request = {};
            pending++;
            const finish = () => {
              request.result = run();
              request.onsuccess?.();
              if (--pending === 0) tx.oncomplete?.();
            };
            if (hold && ((kind === "scan" && holdFirstScan) || (kind === "key" && holdFirstKey) || (kind === "import" && holdFirstImport))) {
              hold = false; release = finish;
              fail = () => { tx.error = new Error("old admission failed"); tx.onabort?.(); };
              held.resolve();
            }
            else queueMicrotask(finish);
            return request;
          }
          function matching({ first, last, openFirst, openLast }) {
            return [...entries.values()].filter(({ key }) => compare(key, first) >= (openFirst ? 1 : 0) &&
              compare(key, last) <= (openLast ? -1 : 0)).sort((a, b) => compare(a.key, b.key));
          }
          const store = {
            get: key => call(() => entries.get(JSON.stringify(key))?.command),
            getKey: key => call(() => entries.has(JSON.stringify(key)) ? key : undefined, "key"),
            getAll: (range, limit) => call(() => matching(range).slice(0, limit).map(row => row.command), "scan"),
            getAllKeys: (range, limit) => call(() => matching(range).slice(0, limit).map(row => row.key), "import"),
            add: (command, key) => call(() => entries.set(JSON.stringify(key), { command, key })),
            put: (command, key) => call(() => entries.set(JSON.stringify(key), { command, key })),
            delete: key => call(() => entries.delete(JSON.stringify(key))),
          };
          return tx;
        },
      } };
      queueMicrotask(() => request.onsuccess());
      return request;
    },
  };
  return { indexedDB, IDBKeyRange, held: held.promise, release: () => release?.(), fail: () => fail?.() };
}


test("mounted Pack keeps selected claims separate and parks unrelated failures", {timeout:10000}, async t => {
  const dir = fileURLToPath(new URL(".",import.meta.url));
  const {outputFiles:[bundle]} = await build({stdin:{contents:'export { readWorkspaceView } from "./src/api.js"; export { TacticPacks } from "./src/tactic_packs.jsx"; export { Notifications } from "./src/notifications.jsx";',resolveDir:dir},bundle:true,platform:"node",format:"cjs",external:["react","react-dom"],loader:{".svg":"dataurl"},write:false});
  const {document,window} = parseHTML("<html><body><main></main></body></html>");
  window.matchMedia = () => Object.assign(new window.EventTarget(),{matches:true});
  t.after(installBoardGeometry(window));
  const command = play => ({kind:"move",intent:{dataset:"A",play,step:0,played:"e2e4"}});
  const journal = puzzleJournal([[['tactics','A','move',7,0,'e2e4'],command(7)],[['tactics','A','move',9,0,'e2e4'],command(9)]]);
  const sessions = new Map([["tempo.tactic-pack-session",JSON.stringify({dataset:"A",revision:"R",theme:"hangingPiece",band:null,play:7,request:null})]]);
  const storage = {getItem:key=>sessions.get(key)??null,setItem:(key,value)=>sessions.set(key,value),removeItem:key=>sessions.delete(key)};
  const globals = {window,document,HTMLElement:window.HTMLElement,IS_REACT_ACT_ENVIRONMENT:true,sessionStorage:storage,localStorage:storage,...journal,
    requestAnimationFrame:callback=>setTimeout(callback,0),cancelAnimationFrame:clearTimeout,getComputedStyle:()=>({getPropertyValue:()=>""}),ResizeObserver:class{observe(){} disconnect(){}}};
  const original=Object.fromEntries(Object.keys(globals).map(key=>[key,Object.getOwnPropertyDescriptor(globalThis,key)]));
  for(const [key,value] of Object.entries(globals)) Object.defineProperty(globalThis,key,{configurable:true,writable:true,value});
  const module={exports:{}};
  new Function("require","module","exports",bundle.text)(createRequire(import.meta.url),module,module.exports);
  const {TacticPacks,Notifications}=module.exports;
  const root=createRoot(document.querySelector("main"));
  const board=new Chess();
  const view={dataset:"A",mode:"practice",play:7,puzzle:"p7",color:"white",fen:board.fen(),legal:board.moves({verbose:true}).map(move=>move.lan),step:0,result:null,solution:null,last_move:null};
  const held=Promise.withResolvers(), read=Promise.withResolvers();
  const decoding=Promise.withResolvers(), started=Promise.withResolvers();
  let reads=0;
  const posts=[];
  t.mock.method(globalThis,"fetch",async (path,options)=>{
    const url=new URL(path,"http://tempo.test");
    if(url.pathname==="/api/context") return Response.json({dataset:"A"});
    if(url.pathname==="/api/tactics/packs") return Response.json({dataset:"A",revision:"R",themes:[]});
    if(url.pathname==="/api/tactics/plays/7") {
      if (++reads === 1) return { ok:true, json:()=>{started.resolve(); return decoding.promise;} };
      read.resolve(); await held.promise; return Response.json(view);}
    if(url.pathname==="/api/tactics/plays/move") {posts.push(JSON.parse(options.body)); return Response.json({error:"retry"},{status:503});}
    if(url.pathname==="/api/tactics/plays") return Response.json([]);
    return Response.json(null);
  });
  const delay=ms=>new Promise(resolve=>setTimeout(resolve,ms));
  try {
    const prior=new AbortController();
    const retired=module.exports.readWorkspaceView("tactics/plays/7",prior.signal,{key:"tactics/plays"});
    await started.promise;
    prior.abort();
    await assert.rejects(retired,{name:"AbortError"});
    await act(async()=>root.render(createElement(Notifications,null,createElement(TacticPacks,{sounds:{play(){},cancel(){}}}))));
    await act(async()=>{await delay(100)});
    assert.equal(reads,1,"a pack restore must wait for the previous play decoder");
    await act(async()=>decoding.resolve(view));
    await Promise.race([read.promise,delay(2000).then(()=>{throw new Error("selected claim was not read");})]);
    await act(async()=>{await delay(100)});
    assert.deepEqual(posts.map(p=>p.play),[9],"background recovery skips the unresolved selected play");
    await act(async()=>{held.resolve(); await delay(100)});
    await act(async()=>{await delay(100)});
    assert.deepEqual(posts.map(p=>p.play),[9,7],"selected lane resumes its exact decision after its read");
    await act(async()=>{await delay(100)});
    assert.equal(posts.filter(p=>p.play===9).length,1,"failed unrelated recovery stays parked without automatic retry");
  } finally {
    decoding.resolve(view);
    held.resolve();
    await act(async()=>root.unmount());
    for(const [key,descriptor] of Object.entries(original)) descriptor?Object.defineProperty(globalThis,key,descriptor):delete globalThis[key];
  }
});


test("mounted Pack stops an in-flight scan when covered and resumes its retained command", {timeout:10000}, async t => {
  const dir=fileURLToPath(new URL(".",import.meta.url));
  const {outputFiles:[bundle]}=await build({stdin:{contents:'export { TacticPacks } from "./src/tactic_packs.jsx"; export { Notifications } from "./src/notifications.jsx";',resolveDir:dir},bundle:true,platform:"node",format:"cjs",external:["react","react-dom"],loader:{".svg":"dataurl"},write:false});
  const {document,window}=parseHTML("<html><body><main></main></body></html>");
  window.matchMedia=()=>Object.assign(new window.EventTarget(),{matches:true});
  t.after(installBoardGeometry(window));
  const command={kind:"move",intent:{dataset:"A",play:9,step:0,played:"e2e4"}};
  const journal=puzzleJournal([[['tactics','A','move',9,0,'e2e4'],command]],true);
  const storage={getItem:()=>null,setItem(){},removeItem(){}};
  const globals={window,document,HTMLElement:window.HTMLElement,IS_REACT_ACT_ENVIRONMENT:true,sessionStorage:storage,localStorage:storage,indexedDB:journal.indexedDB,IDBKeyRange:journal.IDBKeyRange,
    requestAnimationFrame:callback=>setTimeout(callback,0),cancelAnimationFrame:clearTimeout,getComputedStyle:()=>({getPropertyValue:()=>""}),ResizeObserver:class{observe(){} disconnect(){}}};
  const original=Object.fromEntries(Object.keys(globals).map(key=>[key,Object.getOwnPropertyDescriptor(globalThis,key)]));
  for(const [key,value] of Object.entries(globals)) Object.defineProperty(globalThis,key,{configurable:true,writable:true,value});
  const module={exports:{}};
  new Function("require","module","exports",bundle.text)(createRequire(import.meta.url),module,module.exports);
  const root=createRoot(document.querySelector("main"));
  const posts=[];
  t.mock.method(globalThis,"fetch",async (path,options)=>{
    const url=new URL(path,"http://tempo.test");
    if(url.pathname==="/api/context") return Response.json({dataset:"A"});
    if(url.pathname==="/api/tactics/packs") return Response.json({dataset:"A",revision:"R",themes:[]});
    if(url.pathname==="/api/tactics/plays/move") {posts.push(JSON.parse(options.body));return Response.json({error:"retry"},{status:503});}
    return Response.json(null);
  });
  const sounds={play(){},cancel(){}};
  const render=overlayOpen=>root.render(createElement(module.exports.Notifications,null,createElement(module.exports.TacticPacks,{sounds,overlayOpen})));
  const delay=ms=>new Promise(resolve=>setTimeout(resolve,ms));
  try {
    await act(async()=>render(false));
    await Promise.race([journal.held,delay(2000).then(()=>{throw new Error("scan was not held");})]);
    await act(async()=>render(true));
    journal.release();
    await act(async()=>{await delay(50)});
    assert.deepEqual(posts,[],"covered Pack must not deliver a previously read command");
    await act(async()=>render(false));
    await act(async()=>{await delay(150)});
    assert.deepEqual(posts,[command.intent],"visible Pack recovers the exact retained command");
  } finally {
    journal.release();
    await act(async()=>root.unmount());
    for(const [key,descriptor] of Object.entries(original)) descriptor?Object.defineProperty(globalThis,key,descriptor):delete globalThis[key];
  }
});

test("puzzle recovery yields a bounded page without mutating caller selection or cursor", async () => {
  const dir=fileURLToPath(new URL(".",import.meta.url));
  const {outputFiles:[bundle]}=await build({stdin:{contents:'export { iteratePuzzleRecovery } from "./src/puzzle_play.jsx";',resolveDir:dir},bundle:true,platform:"node",format:"cjs",external:["react","react-dom"],loader:{".svg":"dataurl"},write:false});
  const commands=Array.from({length:10},(_,i)=>{
    const play=i+1,command={kind:"move",intent:{dataset:"A",play,step:0,played:"e2e4"}};
    return [["tactics","A","move",play,0,"e2e4"],command];
  });
  const journal=puzzleJournal(commands);
  const {window,document}=parseHTML("<html><body></body></html>");
  const globals={window,document,indexedDB:journal.indexedDB,IDBKeyRange:journal.IDBKeyRange,sessionStorage:{getItem:()=>null}};
  const original=Object.fromEntries(Object.keys(globals).map(key=>[key,Object.getOwnPropertyDescriptor(globalThis,key)]));
  for(const [key,value] of Object.entries(globals)) Object.defineProperty(globalThis,key,{configurable:true,writable:true,value});
  try {
    const module={exports:{}};
    new Function("require","module","exports",bundle.text)(createRequire(import.meta.url),module,module.exports);
    const page={};
    const iterator=module.exports.iteratePuzzleRecovery("tactics",{dataset:"A",page,signal:new AbortController().signal});
    const candidates=[],progress=[];
    let decision,done;
    for (;;) {
      const next=await iterator.next(decision);
      decision=undefined;
      if(next.done){done=next.value;break;}
      if(next.value.kind==="candidate"){candidates.push(next.value.command.intent.play);decision="skip";}
      else if(next.value.kind==="progress")progress.push(next.value.key);
      else assert.fail(`unexpected ${next.value.kind}`);
    }
    assert.equal(done,false,"a full page leaves remaining work for another pass");
    assert.deepEqual(candidates,[1,2,3,4,5,6,7,8]);
    assert.equal(progress.length,8);
    assert.deepEqual(page,{},"the caller alone owns its cursor");
  } finally {
    for(const [key,descriptor] of Object.entries(original)) descriptor?Object.defineProperty(globalThis,key,descriptor):delete globalThis[key];
  }
});

for (const stage of ["waiting", "sent", "import"]) test(`mounted Pack rechecks a selected claim when unrelated delivery is ${stage}`, {timeout:10000}, async t => {
  const dir=fileURLToPath(new URL(".",import.meta.url));
  const {outputFiles:[bundle]}=await build({stdin:{contents:'export { TacticPacks } from "./src/tactic_packs.jsx"; export { Notifications } from "./src/notifications.jsx";',resolveDir:dir},bundle:true,platform:"node",format:"cjs",external:["react","react-dom"],loader:{".svg":"dataurl"},write:false});
  const {document,window}=parseHTML("<html><body><main></main></body></html>");
  window.matchMedia=()=>Object.assign(new window.EventTarget(),{matches:true});
  t.after(installBoardGeometry(window));
  const command={kind:"move",intent:{dataset:"A",play:9,step:0,played:"e2e4"}};
  const journal=puzzleJournal(stage === "import" ? [] : [[['tactics','A','move',9,0,'e2e4'],command]],false,stage === "waiting",stage === "import");
  const sessions=new Map(stage === "import" ? [["tempo.lichess.v1.tactics",JSON.stringify(command)]] : []);
  const storage={getItem:key=>sessions.get(key)??null,setItem:(key,value)=>sessions.set(key,value),removeItem:key=>sessions.delete(key)};
  const globals={window,document,HTMLElement:window.HTMLElement,IS_REACT_ACT_ENVIRONMENT:true,sessionStorage:storage,localStorage:storage,indexedDB:journal.indexedDB,IDBKeyRange:journal.IDBKeyRange,
    requestAnimationFrame:callback=>setTimeout(callback,0),cancelAnimationFrame:clearTimeout,getComputedStyle:()=>({getPropertyValue:()=>""}),ResizeObserver:class{observe(){} disconnect(){}}};
  const original=Object.fromEntries(Object.keys(globals).map(key=>[key,Object.getOwnPropertyDescriptor(globalThis,key)]));
  for(const [key,value] of Object.entries(globals)) Object.defineProperty(globalThis,key,{configurable:true,writable:true,value});
  const module={exports:{}};
  new Function("require","module","exports",bundle.text)(createRequire(import.meta.url),module,module.exports);
  const root=createRoot(document.querySelector("main"));
  const board=new Chess();
  const view={dataset:"A",mode:"practice",play:9,puzzle:"p9",color:"white",fen:board.fen(),legal:board.moves({verbose:true}).map(move=>move.lan),step:0,result:null,solution:null,last_move:null};
  const posted=Promise.withResolvers(), response=Promise.withResolvers(), selectedRead=Promise.withResolvers();
  const posts=[];
  t.mock.method(globalThis,"fetch",async (path,options)=>{
    const url=new URL(path,"http://tempo.test");
    if(url.pathname==="/api/context") return Response.json({dataset:"A"});
    if(url.pathname==="/api/tactics/packs") return Response.json({dataset:"A",revision:"R",themes:[{key:"hangingPiece"}]});
    if(url.pathname==="/api/tactics/packs/hangingPiece") return Response.json({revision:"R",packs:[]});
    if(url.pathname==="/api/tactics/plays") return Response.json([{play:9,puzzle:"p9"}]);
    if(url.pathname==="/api/tactics/plays/9") {selectedRead.resolve();return Response.json(view);}
    if(url.pathname==="/api/tactics/plays/move") {posts.push(JSON.parse(options.body));posted.resolve();await response.promise;return Response.json({error:"selected failed"},{status:503});}
    return Response.json(null);
  });
  const delay=ms=>new Promise(resolve=>setTimeout(resolve,ms));
  const button=()=>[...document.querySelectorAll("button")].find(node=>node.textContent==="Resume p9");
  try {
    await act(async()=>root.render(createElement(module.exports.Notifications,null,createElement(module.exports.TacticPacks,{sounds:{play(){},cancel(){}}}))));
    await Promise.race([stage !== "sent" ? journal.held : posted.promise,delay(2000).then(()=>{throw new Error("unrelated delivery did not reach the expected stage");})]);
    for(let poll=0;poll<60&&!button();poll++) await act(async()=>{await delay(20)});
    assert.ok(button(),"in-progress selected play is available");
    await act(async()=>button().click());
    await Promise.race([selectedRead.promise,delay(2000).then(()=>{throw new Error("selected read did not start");})]);
    await Promise.race([posted.promise,delay(2000).then(()=>{throw new Error("delivery did not start");})]);
    assert.deepEqual(posts,[command.intent]);
    if (stage === "waiting") journal.release();
    else if (stage === "import") journal.fail();
    await act(async()=>{await delay(50)});
    response.resolve();
    await act(async()=>{await delay(100)});
    const alerts=[...document.querySelectorAll('[role="alert"]')].filter(node=>node.textContent.includes("selected failed"));
    assert.equal(alerts.length,1,"selected failure must not also be parked as unrelated recovery");
    assert.doesNotMatch(document.body.textContent,/Tempo could not access its saved puzzle commands/,"old import failure must not publish for the selected claim");
    assert.equal(posts.length,1,"selected and unrelated lanes do not duplicate the command");
  } finally {
    journal.release(); response.resolve();
    await act(async()=>root.unmount());
    for(const [key,descriptor] of Object.entries(original)) descriptor?Object.defineProperty(globalThis,key,descriptor):delete globalThis[key];
  }
});

for (const staleCase of ["obsolete", "current"]) test(`mounted Pack handles ${staleCase} stale delivery without losing context or spinning`, {timeout:10000}, async t => {
  const dir=fileURLToPath(new URL(".",import.meta.url));
  const {outputFiles:[bundle]}=await build({stdin:{contents:'export { TacticPacks } from "./src/tactic_packs.jsx"; export { Notifications } from "./src/notifications.jsx";',resolveDir:dir},bundle:true,platform:"node",format:"cjs",external:["react","react-dom"],loader:{".svg":"dataurl"},write:false});
  const {document,window}=parseHTML("<html><body><main></main></body></html>");
  window.matchMedia=()=>Object.assign(new window.EventTarget(),{matches:true});
  t.after(installBoardGeometry(window));
  const old={kind:"move",intent:{dataset:"A",play:9,step:0,played:"e2e4"}};
  const journal=puzzleJournal([[['tactics','A','move',9,0,'e2e4'],old]]);
  const storage={getItem:()=>null,setItem(){},removeItem(){}};
  const globals={window,document,HTMLElement:window.HTMLElement,IS_REACT_ACT_ENVIRONMENT:true,sessionStorage:storage,localStorage:storage,indexedDB:journal.indexedDB,IDBKeyRange:journal.IDBKeyRange,
    requestAnimationFrame:callback=>setTimeout(callback,0),cancelAnimationFrame:clearTimeout,getComputedStyle:()=>({getPropertyValue:()=>""}),ResizeObserver:class{observe(){} disconnect(){}}};
  const original=Object.fromEntries(Object.keys(globals).map(key=>[key,Object.getOwnPropertyDescriptor(globalThis,key)]));
  for(const [key,value] of Object.entries(globals)) Object.defineProperty(globalThis,key,{configurable:true,writable:true,value});
  const module={exports:{}};
  new Function("require","module","exports",bundle.text)(createRequire(import.meta.url),module,module.exports);
  const root=createRoot(document.querySelector("main"));
  const board=new Chess();
  const view={dataset:"A",mode:"practice",play:7,puzzle:"p7",color:"white",fen:board.fen(),legal:board.moves({verbose:true}).map(move=>move.lan),step:0,result:null,solution:null,last_move:null};
  const oldPosted=Promise.withResolvers(), oldResponse=Promise.withResolvers();
  let contexts=0;
  const posts=[];
  t.mock.method(globalThis,"fetch",async (path,options)=>{
    const url=new URL(path,"http://tempo.test");
    if(url.pathname==="/api/context") {contexts++;return Response.json({dataset:"A"});}
    if(url.pathname==="/api/tactics/packs") return Response.json({dataset:"A",revision:"R",themes:[{key:"hangingPiece"}]});
    if(url.pathname==="/api/tactics/packs/hangingPiece") return Response.json({revision:"R",packs:[]});
    if(url.pathname==="/api/tactics/plays") return Response.json([{play:7,puzzle:"p7"}]);
    if(url.pathname==="/api/tactics/plays/7") return Response.json(view);
    if(url.pathname==="/api/tactics/plays/move") {
      const body=JSON.parse(options.body);posts.push(body);
      if(body.play===9 && posts.filter(post=>post.play===9).length===1){oldPosted.resolve();if(staleCase === "obsolete") await oldResponse.promise;return Response.json({code:"stale_dataset"},{status:409});}
      return Response.json({error:"selected failed"},{status:503});
    }
    return Response.json(null);
  });
  const delay=ms=>new Promise(resolve=>setTimeout(resolve,ms));
  const button=text=>[...document.querySelectorAll("button")].find(node=>node.textContent===text);
  const sounds={play(){},cancel(){}};
  const render=overlayOpen=>root.render(createElement(module.exports.Notifications,null,createElement(module.exports.TacticPacks,{sounds,overlayOpen})));
  try {
    await act(async()=>render(false));
    await Promise.race([oldPosted.promise,delay(2000).then(()=>{throw new Error("old delivery did not start");})]);
    if(staleCase === "current") {
      await act(async()=>{await delay(120)});
      assert.equal(posts.filter(post=>post.play===9).length,1,"current stale failure must not cause an unbounded retry loop");
      assert.ok(contexts <= 2,"current stale failure must not continuously reread context");
      assert.match(document.body.textContent,/Retry/,"current stale failure remains visible for deliberate recovery");
      return;
    }
    await act(async()=>render(true));
    await act(async()=>render(false));
    for(let poll=0;poll<60&&!button("Resume p7");poll++) await act(async()=>{await delay(20)});
    assert.ok(button("Resume p7"));
    await act(async()=>button("Resume p7").click());
    for(let poll=0;poll<60&&!button("Reveal answer");poll++) await act(async()=>{await delay(20)});
    assert.ok(button("Reveal answer"));
    await act(async()=>button("Reveal answer").click());
    for(let poll=0;poll<60&&!button("Retry");poll++) await act(async()=>{await delay(20)});
    assert.ok(button("Retry"));
    assert.equal(contexts,2,"selected command reacquires its dataset after uncovering");
    oldResponse.resolve();
    await act(async()=>{await delay(100)});
    await act(async()=>button("Retry").click());
    await act(async()=>{await delay(100)});
    assert.equal(contexts,2,"obsolete stale response must not erase the new dataset context");
    assert.equal(posts.filter(post=>post.play===7).length,2,"selected retry retains its exact intent");
  } finally {
    oldResponse.resolve();
    await act(async()=>root.unmount());
    for(const [key,descriptor] of Object.entries(original)) descriptor?Object.defineProperty(globalThis,key,descriptor):delete globalThis[key];
  }
});

test("mounted Pack restores accepted Start by play even when the board is unavailable", {timeout:10000}, t => packStart(t));
test("Pack Start keeps its physical slot across timeout and remount", {timeout:10000}, t => packStart(t, true));

async function packStart(t, timeout = false) {
  const dir = fileURLToPath(new URL(".",import.meta.url));
  const {outputFiles:[bundle]} = await build({stdin:{contents:'export { TacticPacks } from "./src/tactic_packs.jsx"; export { Notifications } from "./src/notifications.jsx";',resolveDir:dir},bundle:true,platform:"node",format:"cjs",external:["react","react-dom"],loader:{".svg":"dataurl"},write:false});
  const {document,window} = parseHTML("<html><body><main></main></body></html>");
  window.matchMedia = () => Object.assign(new window.EventTarget(),{matches:true});
  t.after(installBoardGeometry(window));
  const journal = puzzleJournal([]);
  const sessions = new Map([["tempo.tactic-pack-session", JSON.stringify({dataset:"A", revision:"R", theme:"hangingPiece", band:1})]]);
  const storage = {getItem:key=>sessions.get(key)??null,setItem:(key,value)=>sessions.set(key,value),removeItem:key=>sessions.delete(key)};
  const globals = {window,document,HTMLElement:window.HTMLElement,IS_REACT_ACT_ENVIRONMENT:true,sessionStorage:storage,localStorage:storage,...journal,
    requestAnimationFrame:callback=>setTimeout(callback,0),cancelAnimationFrame:clearTimeout,getComputedStyle:()=>({getPropertyValue:()=>""}),ResizeObserver:class{observe(){} disconnect(){}}};
  const original=Object.fromEntries(Object.keys(globals).map(key=>[key,Object.getOwnPropertyDescriptor(globalThis,key)]));
  for(const [key,value] of Object.entries(globals)) Object.defineProperty(globalThis,key,{configurable:true,writable:true,value});
  const module={exports:{}};
  new Function("require","module","exports",bundle.text)(createRequire(import.meta.url),module,module.exports);
  const {TacticPacks,Notifications}=module.exports;
  const root=createRoot(document.querySelector("main"));
  const board=new Chess();
  const view={dataset:"A",mode:"first",play:7,puzzle:"p7",color:"white",fen:board.fen(),legal:board.moves({verbose:true}).map(move=>move.lan),step:0,result:null,solution:null,last_move:null};
  const starts = [];
  let withheld = true, reads = 0;
  let held = timeout && Promise.withResolvers();
  t.mock.method(globalThis, "fetch", async (path, options) => {
    switch (new URL(path, "http://tempo.test").pathname) {
      case "/api/context": return Response.json({dataset:"A"});
      case "/api/tactics/packs": return Response.json({dataset:"A", revision:"R", themes:[{key:"hangingPiece"}]});
      case "/api/tactics/packs/hangingPiece": return Response.json({revision:"R", packs:[{band:1,done:0}]});
      case "/api/tactics/packs/hangingPiece/1": return Response.json({revision:"R", puzzles:[{puzzle:"p7",done:false}]});
      case "/api/tactics/plays":
        if (!options.body) return Response.json([]);
        starts.push(JSON.parse(options.body));
        if (held) return { ok: true, json: () => held.promise };
        return Response.json({dataset:"A", play:7, request:starts.length === 1 ? crypto.randomUUID() : starts.at(-1).request, accepted:true, code:"view_unavailable"});
      case "/api/tactics/plays/7":
        reads++;
        return withheld ? Response.json({code:"opening_answer_withheld"}, {status:409}) : Response.json(view);
      default: return Response.json(null);
    }
  });
  const mount = () => act(async () => root.render(createElement(Notifications,null,createElement(TacticPacks,{sounds:{play(){},cancel(){}}}))));
  const button = label => [...document.querySelectorAll("button")].find(el => el.textContent === label);
  try {
    await mount();
    if (timeout) t.mock.timers.enable({ apis: ["setTimeout"] });
    await act(async () => button("Play next puzzle").click());
    if (timeout) {
      assert.equal(starts.length, 1);
      await act(async () => t.mock.timers.tick(5001));
      await act(async () => button("Retry").click());
      await act(async () => root.render(null));
      await mount();
      const outstanding = starts.length;
      await act(async () => held.resolve(view));
      assert.equal(outstanding, 1, "one unresolved Start across retry and remount");
      assert.equal(button("Reveal answer"), undefined);
      held = null;
      withheld = false;
      await act(async () => root.render(null));
      await mount();
      assert.deepEqual(starts, [starts[0], starts[0]]);
      assert.ok(button("Reveal answer"));
      return;
    }
    assert.equal(reads, 0, "a mismatched request never authorizes a play read");
    assert.equal(JSON.parse(storage.getItem("tempo.tactic-pack-session")).request, starts[0].request);
    await act(async () => button("Retry").click());
    assert.deepEqual(starts[1], starts[0]);
    assert.equal(reads, 1, "accepted receipt must lead to an addressed read");
    assert.equal(JSON.parse(storage.getItem("tempo.tactic-pack-session")).play, 7);
    assert.ok(button("Retry"));
    assert.equal(button("Reveal answer"), undefined);
    await act(async () => root.render(null));
    withheld = false;
    await mount();
    assert.ok(button("Reveal answer"));
    assert.equal(starts.length, 2, "only the mismatched receipt required redelivery");
    assert.equal(reads, 2);
  } finally {
    await act(async () => root.unmount());
    for (const [key,descriptor] of Object.entries(original)) descriptor ? Object.defineProperty(globalThis,key,descriptor) : delete globalThis[key];
  }
}
