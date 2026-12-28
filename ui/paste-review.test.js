import assert from "node:assert/strict";
import { createRequire } from "node:module";
import { test } from "node:test";
import { fileURLToPath } from "node:url";
import { Chess } from "chess.js";
import { build } from "esbuild";
import { parseHTML } from "linkedom";
import { act, createElement } from "react";
import { createRoot } from "react-dom/client";
async function reviewComponent() {
  const { outputFiles: [bundle] } = await build({
    absWorkingDir: fileURLToPath(new URL(".", import.meta.url)),
    entryPoints: ["src/games.jsx"],
    bundle: true,
    platform: "node",
    format: "cjs",
    external: ["react", "react-dom"],
    loader: { ".svg": "dataurl" },
    write: false,
  });
  const module = { exports: {} };
  const load = new Function("require", "module", "exports", bundle.text);
  load(createRequire(import.meta.url), module, module.exports);
  return module.exports.Games;
}
import { installBoardGeometry, playBoardMove } from "./board-fixture.js";
import { playerColor, scanPlan, scanState, terminalGap } from "./src/paste_review.js";

test("select only unambiguous players and skip the missed book turn", () => {
  const game = new Chess();
  game.loadPgn("1. e4 e5 2. Nf3 Nc6 3. Bb5 a6 *");
  const history = game.history({verbose:true});
  const players = {white:"Andy",black:"Other"};
  assert.equal(playerColor(players,{lichess:"andy"}),"white");
  assert.equal(playerColor(players,{lichess:"andy",chesscom:"other"}),null);
  for (const [color,kind,ply,expected] of [["black","miss",1,[3,5]],["white","miss",0,[2,4]],
    ["black","gap",0,[1,3,5]],["white","gap",2,[2,4]],["white","covered",6,[]]]) {
    assert.deepEqual(scanPlan(history,color,{kind,ply}).turns.map(t=>t.ply),expected);
  }
});

test("present confirmed first mistakes and endgame independently, retaining gaps", () => {
  const end = "4k3/8/8/8/8/8/8/4K3 w - - 0 1";
  const before = new Chess().fen();
  const plan = scanPlan([before,before,before,end,end].map(fen=>({color:"w",before:fen,after:fen})), "white",{kind:"gap",ply:0});
  const result = scanState(plan,[{confirm:true},null,{done:true,hit:{loss:101}},{done:true},{done:true,hit:{mate:"allowed"}}]);
  assert.equal(result.checked,3);
  assert.equal(result.first.ply,2);
  assert.equal(result.first.provisional,true);
  assert.equal(result.ending.ply,4);
  assert.equal(result.ending.provisional,false);
});

async function mountGames(t) {
  const { document, window } = parseHTML("<html><body><main></main></body></html>");
  t.after(installBoardGeometry(window));
  window.matchMedia = () => ({matches:true});
  Object.assign(globalThis,{document,window,IS_REACT_ACT_ENVIRONMENT:true});
  globalThis.requestAnimationFrame = callback => setTimeout(callback,0);
  globalThis.cancelAnimationFrame = clearTimeout;
  const root = createRoot(document.querySelector("main"));
  t.after(async()=>{await act(async()=>root.unmount());});
  const Component = await reviewComponent();
  const storage = new Map();
  Object.defineProperty(navigator, "locks", {configurable:true, value:{request:async (name, options, task) => task()}});
  t.after(() => { delete navigator.locks; });
  Object.defineProperty(window, "localStorage", { configurable:true, value:{
    getItem:key=>storage.get(key), setItem:(key,value)=>storage.set(key,value), removeItem:key=>storage.delete(key)
  }});
  return { Component, root, document, window, storage };
}

test("mounted paste review keeps retry ungraded and discards a late evaluation", async t => {
  const {Component, root, document, window, storage} = await mountGames(t);
  const calls = [];
  const attempts = [];
  let release, repeated, withheld = false;
  t.mock.method(globalThis,"fetch",async(path,options)=>{
    if (path === "/api/games/jobs" || path === "/api/games") return Response.json([]);
    if (path === "/api/context") return Response.json({dataset:"demo"});
    calls.push(path);
    if(path==="/api/settings") return Response.json({lichess:"learner"});
    if (repeated) {
      if (path === "/api/games/preview-pgn") return Response.json({ white: "Learner", route: repeated });
      if (path === "/api/games/preview") return Response.json({ ply: repeated.moves.length - (repeated.moves.at(-1) === "e2e4" ? 2 : 1), kind: "gap", answers: [] });
      if (path === "/api/games/review/start") return Response.json({command:JSON.parse(options.body).command, state:"complete",records:[{done:true}]});
    }
    if(path==="/api/games/preview-pgn") return Response.json({white:"Learner",route:{fen:new Chess().fen(),moves:["d2d4","d7d5","c2c4"]}});
    if(path==="/api/games/preview") {
      const { practice } = JSON.parse(options.body);
      if (practice) {
        attempts.push(practice.movement);
        assert.equal(practice.ply, 0);
        assert.equal(practice.revision, "v1");
      }
      if (withheld) return Response.json({ kind: "unavailable" });
      return Response.json({ revision: "v1", ply: 0, kind: "miss", answers: practice && practice.movement !== "d2d4" ? ["e2e4"] : [] });
    }
    if(path==="/api/games/review/start") {
      assert.deepEqual(JSON.parse(options.body).moves,["d2d4","d7d5","c2c4"]);
      return new Promise(resolve=>{release=()=>resolve(Response.json({command:JSON.parse(options.body).command,state:"complete",records:[{done:true}]}));});
    }
    throw new Error(path);
  });
  await act(async()=>root.render(createElement(Component,{dataset:"demo",sounds:{play(){}}})));
  const tap = label => act(async()=>[...document.querySelectorAll("button")].find(b=>b.textContent===label).click());
  await tap("Review a game");
  const field=document.querySelector("textarea");
  await act(async()=>{field.value="1. d4 d5 2. c4 *";field.dispatchEvent(new window.Event("input",{bubbles:true}));});
  await act(async()=>document.querySelector("form").dispatchEvent(new window.Event("submit",{bubbles:true})));
  assert.match(document.body.textContent,/What do you play/);
  assert.doesNotMatch(document.body.textContent,/In book e4/);
  const move = uci => act(async () => {
    playBoardMove(window, document.querySelector('[aria-label="Interactive chessboard"]'), uci);
    await new Promise(resolve => setTimeout(resolve, 20));
  });
  await move("d2d4");
  assert.match(document.body.textContent, /Try another move/);
  await move("e2e4");
  assert.match(document.body.textContent, /Correct. No grade/);
  await tap("Try again");
  await tap("Reveal answer");
  assert.match(document.body.textContent,/In book e4/);
  withheld = true;
  await act(async () => {
    Object.defineProperty(document, "hidden", {value:true, configurable:true});
    document.dispatchEvent(new window.Event("visibilitychange"));
    Object.defineProperty(document, "hidden", {value:false, configurable:true});
    document.dispatchEvent(new window.Event("visibilitychange"));
  });
  assert.doesNotMatch(document.body.textContent, /In book e4/);
  await tap("Reveal answer");
  assert.match(document.body.textContent, /unavailable/i);
  assert.doesNotMatch(document.body.textContent, /In book e4/);
  await tap("New game");
  await act(async()=>release());
  assert.deepEqual(calls,["/api/games/preview-pgn","/api/settings","/api/games/preview","/api/games/review/start",...Array(4).fill("/api/games/preview")]);
  assert.deepEqual(attempts, ["d2d4","e2e4",null,null]);
  assert.doesNotMatch(document.body.textContent,/First mistake/);

  // Two knight cycles leave a claimable draw, but White continued with e4.
  for (const [cycles, canAdd] of [[2, true], [4, false]]) {
    const game = new Chess();
    for (let i = 0; i < cycles; i++) {
      for (const move of ["Nf3", "Nf6", "Ng1", "Ng8"]) game.move(move);
    }
    if (canAdd) game.move("e4");
    repeated = { fen: new Chess().fen(), moves: game.history({ verbose: true }).map(move => move.lan) };
    await act(async () => {
      const input = document.querySelector("textarea");
      input.value = game.pgn();
      input.dispatchEvent(new window.Event("input", { bubbles: true }));
    });
    await act(async () => document.querySelector("form").dispatchEvent(new window.Event("submit", { bubbles: true })));
    assert.match(document.body.textContent, /Extend your repertoire/);
    assert.equal(document.body.textContent.includes("Add to repertoire"), canAdd);
    await tap("New game");
  }
});

test("claimable 50-move draws allow gap replies, automatic draws and mate do not", () => {
  for (const [clock, terminal] of [[100, false], [149, false], [150, true]]) {
    const game = new Chess(new Chess().fen().replace(" 0 1", ` ${clock} 80`));
    assert.equal(terminalGap(game, [], 0), terminal);
  }
  assert.ok(terminalGap(new Chess("4k3/8/8/8/8/8/8/4K3 w - - 0 1"), [], 0));
  assert.ok(terminalGap(new Chess("7k/6Q1/5K2/8/8/8/8/8 b - - 0 1"), [], 0));
});

async function submitPreview(t, headers, serve, custom, preview) {
  const {Component, root, document, window, storage} = await mountGames(t);
  const route = custom ?? {fen:new Chess().fen(), moves:["e2e4","e7e5","g1f3","b8c6","f1b5"]};
  t.mock.method(globalThis, "fetch", async (path, options) => {
    if (path === "/api/context") return Response.json({dataset:"demo"});
    if (path === "/api/games/jobs" || path === "/api/games") return Response.json([]);
    if (path === "/api/games/preview-pgn") return Response.json({route, ...headers});
    if (path === "/api/games/preview") return preview?.(JSON.parse(options.body), options.signal) ?? Response.json({kind:"miss", ply:0, revision:"v1", answers:[]});
    return serve(path, options);
  });
  await act(async () => root.render(createElement(Component,{dataset:"demo",sounds:{play(){}}})));
  const tap = label => act(async () => [...document.querySelectorAll("button")].find(b => b.textContent.trim() === label).click());
  await tap("Review a game");
  await act(async () => {
    const field = document.querySelector("textarea");
    field.value = "1. e4 e5 2. Nf3 Nc6 3. Bb5 *";
    field.dispatchEvent(new window.Event("input",{bubbles:true}));
  });
  await act(async () => document.querySelector("form").dispatchEvent(new window.Event("submit",{bubbles:true})));
  return {tap, Component, document, window, storage, text: () => document.body.textContent};
}

test("manual side selection stays available and retires a late account match", async t => {
  let release, lookup;
  const {tap, text} = await submitPreview(t, {white:"Me", black:"Opponent"}, (path, options) => {
    if (path === "/api/settings") {
      lookup = options.signal;
      return new Promise(resolve => { release = resolve; });
    }
    return Response.json({loss:0});
  });
  assert.match(text(), /Which side/);
  await tap("Black Opponent");
  assert.ok(lookup.aborted);
  await act(async () => release(Response.json({lichess:"Me"})));
  assert.match(text(), /Playing as black/);
});

import { loadReview, restoreRecords } from "./src/paste_checkpoint.js";
import { scanRules } from "./src/paste_review.js";

function jobServer(observe) {
  let current;
  return (path, options) => {
    assert.match(path, /^\/api\/games\/review\/(start|status|pause|resume|clear)$/);
    const action = path.split("/").pop(), body = JSON.parse(options.body);
    if (action === "start") current = { ...body, state:"complete", records:[{done:true},{done:true}], expires:Date.now()+86400000 };
    else {
      assert.equal(body.browser, current.browser);
      assert.equal(body.review, current.review);
      if (action === "status") assert.deepEqual(Object.keys(body).sort(),["browser","dataset","review"]);
      else {
        if (action !== "clear" && current.command !== body.command) assert.equal(body.expected, current.command);
        current.command = body.command;
        current.state = action === "clear" ? "cleared" : action === "pause" ? "paused" : "running";
      }
    }
    return observe?.(action,body,current,options) ?? Response.json(current);
  };
}

test("waiting for capacity beyond two minutes never stops the scan or restarts work", async t => {
  let now = Date.now(), wake;
  t.mock.method(Date,"now",()=>now);
  const original = globalThis.setTimeout;
  t.mock.method(globalThis,"setTimeout",(fn,ms,...args)=>{
    if (ms === 1500) { wake = fn; return; }
    return original(fn,ms,...args);
  });
  const calls = [];
  const {tap,text} = await submitPreview(t,{},jobServer((action,body,result)=>{
    calls.push(action);
    if (calls.length < 7) return Response.json({...result,state:"waiting",records:[{done:true},{confirm:true}]});
  }));
  assert.deepEqual(calls,[]);
  await tap("White");
  for (let i=0;i<6;i++) {
    assert.match(text(),/Waiting for Stockfish.*1 of 2 checked.*Pause/);
    assert.match(text(),/What do you play/);
    assert.doesNotMatch(text(),/Incomplete|Resume|busy/);
    now += 30000;
    await act(async()=>wake());
  }
  assert.deepEqual(calls,["start",...Array(6).fill("status")]);
  assert.match(text(),/Analysis complete.*2 of 2 checked/);
});

test("confirmed progress survives pause, offline, hiding, closing the phone and reopening", async t => {
  const moves = Array.from({length:43}, (_, i) => ["g1f3","g8f6","f3g1","f6g8"][i%4]);
  const calls = [];
  let completed = false;
  const {tap,text,storage,document,window} = await submitPreview(t,{},jobServer((action,body,result)=>{
    calls.push(action);
    if (action === "start") Object.assign(result,{state:"running",records:[...Array(4).fill({done:true}),{confirm:true}]});
    if (completed && action === "status") Object.assign(result,{state:"complete",records:Array(21).fill({done:true})});
  }),{fen:new Chess().fen(), moves});
  await tap("White");
  assert.match(text(),/4 of 21 checked/);
  await tap("Pause");
  assert.match(text(),/Analysis paused/);
  await tap("Resume");
  assert.match(text(),/Analyzing game/);
  const hide = value => act(async()=>{
    Object.defineProperty(document,"hidden",{value,configurable:true});
    document.dispatchEvent(new window.Event("visibilitychange"));
  });
  await hide(true);
  assert.deepEqual(calls,["start","pause","resume"]);
  await hide(false);
  await act(async()=>window.dispatchEvent(new window.Event("offline")));
  assert.match(text(),/Offline/);
  await act(async()=>window.dispatchEvent(new window.Event("online")));
  await tap("Back to Games");
  assert.deepEqual(calls,["start","pause","resume","status","status"]);
  assert.deepEqual(Object.keys(JSON.parse([...storage.values()][0])).sort(),["browser","command","review"]);
  completed = true;
  await tap("Review a game");
  await tap("Resume review");
  assert.match(text(),/Analysis complete.*21 of 21 checked/);
  assert.deepEqual(calls.slice(5),["status","status"]);
  await tap("New game");
  await tap("Clear review");
  assert.equal(calls.at(-1),"clear");
  assert.doesNotMatch(text(),/Resume review/);
  assert.deepEqual(Object.keys(JSON.parse([...storage.values()][0])).sort(),["browser","cleared","review"]);
});

test("closing the phone lets a journaled start settle and cancels only disposable status", async t => {
  let start, status, accept;
  const calls = [];
  const {tap,text,document,window,storage} = await submitPreview(t,{},jobServer((action,body,result,options)=>{
    calls.push(action);
    if (action === "start") {
      start = options;
      return new Promise(resolve=>{accept=()=>resolve(Response.json({...result,state:"running",records:[]}));});
    }
    if (!status) {
      status = options;
      return new Promise((_,reject)=>status.signal.addEventListener("abort",()=>reject(status.signal.reason)));
    }
  }));
  const hide = hidden => act(async()=>{
    Object.defineProperty(document,"hidden",{value:hidden,configurable:true});
    document.dispatchEvent(new window.Event("visibilitychange"));
  });
  await tap("White");
  await hide(true);
  assert.ok(start.keepalive);
  assert.ok(!start.signal.aborted);
  await act(async()=>accept());
  assert.ok(!JSON.parse([...storage.values()][0]).pending);
  await hide(false);
  await act(async()=>window.dispatchEvent(new window.Event("online")));
  assert.deepEqual(calls,["start","status"]);
  await hide(true);
  assert.ok(status.signal.aborted);
  assert.ok(!status.keepalive);
  await hide(false);
  assert.deepEqual(calls,["start","status","status"]);
  assert.match(text(),/Analysis complete/);
});

test("a lost start receipt replays the exact command, replacements use the same browser", async t => {
  const starts = [];
  const {tap,text,storage} = await submitPreview(t,{},jobServer((action,body)=>{
    if (action !== "start") return;
    starts.push(body);
    if (starts.length === 1) throw new TypeError("interrupted");
  }));
  await tap("White");
  assert.match(text(), /Reconnecting/);
  assert.deepEqual(JSON.parse([...storage.values()][0]).pending.body,starts[0]);
  await tap("Back to Games");
  await tap("Review a game");
  await tap("Resume review");
  assert.deepEqual(starts[1],starts[0]);
  assert.match(text(),/Analysis complete/);
  await tap("Playing as white · Change side");
  await tap("White");
  assert.equal(starts.length,2);
  await tap("Playing as white · Change side");
  await tap("Black");
  assert.equal(starts[2].previous,starts[0].review);
  assert.equal(starts[2].revalidate,undefined);
  assert.equal(starts[2].browser,starts[0].browser);
  assert.notEqual(starts[2].review,starts[0].review);
});

for (const interruption of ["lock timeout","hidden tab"]) test("a control survives pre-journal " + interruption, async t => {
  const calls = [];
  const {tap,window,document,text,storage} = await submitPreview(t,{},jobServer((action,body,result)=>{
    calls.push(action);
    if (action === "start") Object.assign(result,{state:"running",records:[]});
  }));
  await tap("White");
  const lock = navigator.locks.request;
  const hide = hidden => act(async()=>{
    Object.defineProperty(document,"hidden",{value:hidden,configurable:true});
    document.dispatchEvent(new window.Event("visibilitychange"));
  });
  for (const action of ["pause","resume"]) {
    navigator.locks.request = (_, {signal}) => {
      if (interruption === "lock timeout") return Promise.reject(new DOMException("busy","TimeoutError"));
      return new Promise((_,reject)=>signal.addEventListener("abort",()=>reject(signal.reason)));
    };
    await tap(action === "pause" ? "Pause" : "Resume");
    if (interruption === "hidden tab") await hide(true);
    assert.equal(JSON.parse([...storage.values()][0]).pending,undefined);
    navigator.locks.request = lock;
    if (interruption === "hidden tab") await hide(false);
    else await act(async()=>window.dispatchEvent(new window.Event("online")));
    assert.equal(calls.at(-1),action);
    assert.match(text(),action === "pause" ? /Analysis paused/ : /Analyzing game/);
  }
  assert.deepEqual(calls,["start","pause","resume"]);
});

test("an expired unaccepted replacement restores the previous review handle", async t => {
  let first;
  const {tap,storage,text} = await submitPreview(t,{},(path,options)=>{
    const body = JSON.parse(options.body);
    if (!first) first = { ...body, records:[{done:true},{done:true}],state:"complete" };
    if (body.review !== first.review) return Response.json({code:"review_expired"},{status:410});
    return Response.json(first);
  });
  await tap("White");
  const prior = [...storage.values()][0];
  await tap("Playing as white · Change side");
  await tap("Black");
  assert.match(text(),/expired/);
  assert.equal([...storage.values()][0],prior);
  await tap("New game");
  await tap("Resume review");
  assert.match(text(),/Playing as white.*Analysis complete/);
});

test("lost control responses replay one immutable intent before the next control", async t => {
  const controls = [];
  const {tap,text,window,storage} = await submitPreview(t,{},jobServer((action,body,result)=>{
    if (action === "start") Object.assign(result,{state:"running",records:[]});
    if (action === "pause" || action === "clear") {
      controls.push(body);
      if (controls.length % 2) throw new TypeError("response interrupted");
    }
  }));
  await tap("White");
  await tap("Pause");
  assert.match(text(),/Reconnecting/);
  await act(async()=>window.dispatchEvent(new window.Event("online")));
  assert.deepEqual(controls[0],controls[1]);
  assert.match(text(),/Analysis paused/);
  await tap("New game");
  await tap("Clear review");
  assert.match(text(),/Retry Clear review/);
  await tap("Clear review");
  assert.deepEqual(controls[2],controls[3]);
  assert.equal(JSON.parse([...storage.values()][0]).cleared,true);
});

for (const recovery of ["online","reopen","clear"]) for (const action of ["pause","resume"]) {
  test("a lost " + action + " conflict reconciles the same completed review on " + recovery, async t => {
    const calls = [], controls = [];
    let job;
    const {tap,text,window,storage} = await submitPreview(t,{},(path,options)=>{
      const operation = path.split("/").pop();
      const body = JSON.parse(options.body);
      calls.push(operation);
      if (operation === "start") {
        job = {...body,state:action === "pause" ? "running" : "paused",records:[{done:true}]};
        return Response.json(job);
      }
      assert.equal(body.review,job.review);
      assert.equal(body.browser,job.browser);
      if (operation === action) {
        controls.push(body);
        if (controls.length === 1) throw new TypeError("409 lost");
        return Response.json({code:"review_conflict"},{status:409});
      }
      if (operation === "status") return Response.json({...job,state:"complete",records:[{done:true},{done:true}]});
      if (operation === "clear") return Response.json({state:"cleared",command:body.command});
      throw Error(path);
    });
    await tap("White");
    await tap(action === "pause" ? "Pause" : "Resume");
    assert.match(text(),/Reconnecting/);
    if (recovery === "online") await act(async()=>window.dispatchEvent(new window.Event("online")));
    else {
      await tap("New game");
      await tap(recovery === "clear" ? "Clear review" : "Resume review");
    }
    assert.deepEqual(controls[0],controls[1]);
    assert.deepEqual(calls.slice(0,4),["start",action,action,"status"]);
    assert.doesNotMatch(text(),/latest review changed/);
    if (recovery === "clear") {
      assert.equal(calls.at(-1),"clear");
      assert.equal(JSON.parse([...storage.values()][0]).cleared,true);
    } else assert.match(text(),/Analysis complete.*2 of 2 checked/);
  });
}

test("clear forgets the route and reuses the opaque slot for the next game", async t => {
  const starts = [];
  const {tap,document,window,storage,text} = await submitPreview(t,{},jobServer((action,body)=>{
    if (action === "start") starts.push(body);
  }));
  await tap("White");
  await tap("New game");
  await tap("Clear review");
  assert.doesNotMatch(text(),/Resume review/);
  assert.doesNotMatch([...storage.values()][0],/moves|fen|color/);
  await act(async()=>{
    const field = document.querySelector("textarea");
    field.value = "1.e4 e5 2.Nf3 Nc6 3.Bb5 *";
    field.dispatchEvent(new window.Event("input",{bubbles:true}));
  });
  await act(async()=>document.querySelector("form").dispatchEvent(new window.Event("submit",{bubbles:true})));
  await tap("White");
  assert.equal(starts[1].browser,starts[0].browser);
  assert.equal(starts[1].previous,starts[0].review);
  assert.notEqual(starts[1].review,starts[0].review);
});

test("an older tab cannot resurrect or clear an expired or replaced generation", async t => {
  const calls = [];
  const {tap,text,storage,window} = await submitPreview(t,{},jobServer((action,body,result)=>{
    calls.push(action);
    Object.assign(result,{state:"running",records:[]});
  }));
  await tap("White");
  const [key,raw] = [...storage][0];
  storage.delete(key);
  await act(async()=>window.dispatchEvent(new window.Event("storage")));
  assert.match(text(),/latest review changed/);
  assert.equal(storage.size,0);
  storage.set(key,raw);
  await tap("New game");
  const other = JSON.stringify({...JSON.parse(raw),review:crypto.randomUUID()});
  storage.set(key,other);
  await tap("Clear review");
  assert.equal(storage.get(key),other);
  assert.match(text(),/latest review changed/);
  assert.deepEqual(calls,["start"]);
});

test("reopening revalidates the repertoire and replaces stale results, expired handles disappear", async t => {
  let revision = "v1", expired = false;
  const starts = [];
  const {tap,text,storage} = await submitPreview(t,{},jobServer((action,body)=>{
    if (action === "start") starts.push(body);
    if (expired) return Response.json({code:"review_absent"},{status:404});
  }),undefined,()=>Response.json({revision,kind:"miss",ply:0,answers:[]}));
  await tap("White");
  await tap("New game");
  revision = "v2";
  await tap("Resume review");
  assert.equal(starts[1].previous,starts[0].review);
  assert.equal(starts[1].boundary.revision,revision);
  assert.equal(starts[0].revalidate,undefined);
  assert.equal(starts[1].revalidate,true);
  assert.deepEqual(starts[1].records,[]);
  await tap("New game");
  expired = true;
  await tap("Resume review");
  assert.match(text(),/expired/);
  assert.equal(storage.size,0);
});

test("clear during a reopened lookup cannot trigger a replacement on a changed basis", async t => {
  let release, count = 0;
  const calls = [];
  const {tap,storage,text} = await submitPreview(t,{},jobServer(action=>{calls.push(action);}),
    undefined,()=>++count===2 ? new Promise(resolve=>{release=resolve;}) : null);
  await tap("White");
  await tap("New game");
  await tap("Resume review");
  const [key,raw] = [...storage][0], {browser,review} = JSON.parse(raw);
  storage.set(key,JSON.stringify({browser,review,cleared:true}));
  await act(async()=>release(Response.json({kind:"miss",ply:0,revision:"v2",answers:[]})));
  assert.deepEqual(calls,["start","status"]);
  assert.match(text(),/latest review changed/);
  assert.equal(JSON.parse(storage.get(key)).cleared,true);
});

test("a compatible browser-only checkpoint migrates without leaking headers or extending expiry", async t => {
  let input;
  const {tap,storage} = await submitPreview(t,{},jobServer((action,body)=>{ if(action==="start") input=body; }));
  const route = {fen:new Chess().fen(),moves:["e2e4","e7e5","g1f3","b8c6","f1b5"],name:"secret"};
  const expires = Date.now()+50000;
  storage.set("tempo.paste.v1.demo", JSON.stringify({route,color:"white",expires,
    records:[{done:true},{confirm:true}],boundary:JSON.stringify(["miss",0,"v1",scanRules])}));
  await tap("New game");
  await tap("Resume review");
  assert.deepEqual(input.records,[{done:true},{confirm:true}]);
  assert.equal(input.migrated_expires,expires);
  assert.doesNotMatch(JSON.stringify(input),/secret|answers/);
  assert.equal(storage.has("tempo.paste.v1.demo"),false);
});

test("persistent calculation gaps show provisional hits and explicit resume", async t => {
  const {tap,text} = await submitPreview(t,{},jobServer((action,body,result)=>{
    if(action==="start") Object.assign(result,{state:"failed",records:[null,{done:true,hit:{loss:120}}]});
    if(action==="resume") Object.assign(result,{state:"complete",records:[{done:true,hit:{loss:200}},{done:true,hit:{loss:120}}]});
  }));
  await tap("White");
  assert.match(text(),/earlier moves pending.*120 cp/);
  assert.match(text(),/Analysis incomplete.*1 of 2 checked.*Resume/);
  assert.doesNotMatch(text(),/No mistake found/);
  await tap("Resume");
  assert.match(text(),/First mistake.*200 cp/);
  assert.match(text(),/Analysis complete/);
});

function checkpointFixture(t) {
  const values = new Map();
  const localStorage = {
    getItem: key => values.get(key) ?? null,
    setItem: (key, value) => values.set(key, value),
    removeItem: key => values.delete(key)
  };
  const old = globalThis.window;
  globalThis.window = { localStorage };
  const descriptor = Object.getOwnPropertyDescriptor(navigator, "locks");
  const locks = { request: async (name, options, execute) => execute() };
  Object.defineProperty(navigator, "locks", { value: locks, configurable: true });
  t.after(() => {
    globalThis.window = old;
    if (descriptor) Object.defineProperty(navigator, "locks", descriptor);
    else delete navigator.locks;
  });
  const game = new Chess();
  const route = { fen: game.fen(), moves: ["e2e4", "e7e5", "g1f3"], name: "secret" };
  for (const move of route.moves) game.move(move);
  const history = game.history({ verbose: true });
  const book = { kind: "gap", ply: 0, revision: "current", answers: ["secret"] };
  const plan = scanPlan(history, "white", book);
  const open = () => loadReview("x", r => {
    const position = new Chess(r.fen);
    for (const move of r.moves) position.move(move);
  });
  const restore = (saved, side = "white", boundary = book) =>
    restoreRecords(saved, saved.route, side, boundary, plan, history);
  return { values, open, restore, book, route };
}

test("resume checks the rules, side, book revision, legal alternatives and score payload", async t => {
  const { values, open, restore, book, route } = checkpointFixture(t);
  const cp = white => ({kind:"centipawns",white});
  const hit = {loss:scanRules.loss,best:"d2d4",mate:null,bestScore:cp(scanRules.loss),playedScore:cp(0),secondScore:cp(0)};
  const records = [{done:true,hit},{confirm:true}];
  values.set("tempo.paste.v1.x", JSON.stringify({route, color:"white", expires:Date.now()+8000, records, boundary:JSON.stringify([book.kind,book.ply,book.revision,scanRules])}));
  const saved = open();
  assert.deepEqual(restore(saved),records);
  assert.deepEqual(restore(saved,"black"),[]);
  assert.deepEqual(restore(saved,"white",{...book,revision:"changed"}),[]);
  const [key, raw] = [...values][0];
  const value = JSON.parse(raw);
  values.set(key, JSON.stringify({...value,boundary:value.boundary.replace('"version":1','"version":0')}));
  assert.deepEqual(restore(open()),[]);
  for (const invalid of [{best:"d2d6"},{best:"e2e4"},{best:"d2d4q"},{mate:"allowed"},
    {loss:scanRules.loss-1},{bestScore:null},{secondScore:{}},{playedScore:{kind:"mate",winner:"white",moves:-1}}]) {
    value.records[0].hit = {...hit,...invalid};
    values.set(key, JSON.stringify(value));
    assert.deepEqual(restore(open()),[null,{confirm:true}]);
  }
});

test("retained lookup recovers on return and reconnect, fences stale sides and stops after success", async t => {
  const calls = [];
  let stale, held;
  const {tap, text, document, window} = await submitPreview(t, {}, jobServer(),
    undefined, ({color},signal) => {
      calls.push(color);
      if (calls.length === 2) throw new TypeError("connection lost");
      if (calls.length === 3 || calls.length === 4 || calls.length === 5) return Response.json({kind:"unavailable"});
      if (calls.length === 6) return new Promise(resolve => { stale = {resolve,signal}; });
      if (calls.length === 7) return new Promise(resolve => { held = {resolve,signal}; });
    });
  const fire = name => window.dispatchEvent(new window.Event(name));
  const hide = value => {
    Object.defineProperty(document, "hidden", {value, configurable:true});
    document.dispatchEvent(new window.Event("visibilitychange"));
  };
  await tap("White");
  await tap("New game");
  await tap("Resume review");
  await act(async()=>new Promise(resolve=>setTimeout(resolve,1100)));
  assert.match(text(),/comparison unavailable/);
  await act(async()=>{fire("online");fire("online");});
  assert.equal(calls.length,4);
  await act(async()=>{hide(true);fire("online");});
  assert.equal(calls.length,4);
  await act(async()=>hide(false));
  assert.equal(calls.length,5);
  await tap("Retry");
  await act(async()=>{fire("pagehide");fire("online");});
  assert.ok(stale.signal.aborted);
  assert.equal(calls.length,6);
  await act(async()=>fire("pageshow"));
  assert.equal(calls.length,7);
  await tap("Playing as white · Change side");
  assert.ok(held.signal.aborted);
  await tap("Black");
  await act(async()=>{
    for (const delivery of [stale,held]) delivery.resolve(Response.json({kind:"unsupported"}));
    fire("online"); hide(true); hide(false); fire("pageshow");
  });
  assert.deepEqual(calls,[...Array(7).fill("white"),"black"]);
  assert.match(text(),/Playing as black.*Analysis complete/);
});

test("retained comparison recovers from busy preview after reconnect without another event", async t => {
  let calls = 0, held, checks = 0;
  const {tap, text, window} = await submitPreview(t, {}, jobServer(() => { checks++; }), undefined, (_,signal) => {
    calls++;
    if (calls === 2) return new Promise(resolve => { held = {signal,resolve}; });
    if (calls === 3) return new Response(null,{status:503});
  });
  await tap("White");
  await tap("New game");
  await tap("Resume review");
  await act(async()=>{
    window.dispatchEvent(new window.Event("offline"));
    window.dispatchEvent(new window.Event("online"));
  });
  assert.ok(held.signal.aborted);
  assert.equal(calls,3);
  await act(async()=>{
    held.resolve(Response.json({kind:"unsupported"}));
    await new Promise(resolve=>setTimeout(resolve,1100));
  });
  assert.equal(calls,4);
  assert.match(text(),/Analysis complete/);
  assert.equal(checks,3);
});

test("comparison retries exhaust after 1/2/4 seconds and cannot outlive the shared deadline", async t => {
  let now = Date.now(), calls = 0;
  t.mock.method(Date,"now",()=>now);
  const delays = [];
  const {tap,text} = await submitPreview(t,{},jobServer(),undefined,()=>{
    calls++;
    if (calls === 5) now += 14800;
    if (calls <= 5) return new Response(null,{status:503});
  });
  const original = globalThis.setTimeout;
  t.mock.method(globalThis,"setTimeout",(fn,ms,...args)=>{
    if ([1000,2000,4000,200].includes(ms)) {
      delays.push(ms);
      now += ms;
      return queueMicrotask(fn);
    }
    return original(fn,ms,...args);
  });
  await tap("White");
  assert.deepEqual(delays,[1000,2000,4000]);
  assert.equal(calls,4);
  assert.match(text(),/comparison unavailable/);
  await tap("Retry");
  assert.equal(calls,5);
  assert.equal(delays.at(-1),200);
  assert.match(text(),/comparison unavailable/);
  await tap("Retry");
  assert.match(text(),/Analysis complete/);
});

for (const repeated of [false,true]) test("retained lookup wakes once without a page event, second suspension " + repeated, async t => {
  let now = Date.now(), calls = 0, checks = 0, held;
  t.mock.method(Date,"now",()=>now);
  const {tap,text} = await submitPreview(t,{},jobServer(() => { checks++; }),undefined,()=>{
    calls++;
    if (calls === 2) return new Promise((resolve,reject)=>{ held = {resolve,reject}; });
    if (calls === 3 && repeated) now += 180000;
  });
  await tap("White");
  await tap("New game");
  await tap("Resume review");
  assert.equal(calls,2);
  now += 180000;
  await act(async()=>{
    if (repeated) held.reject(new TypeError("connection lost"));
    else held.resolve(Response.json({kind:"unsupported"}));
  });
  assert.equal(calls,3);
  if (repeated) {
    assert.match(text(),/comparison unavailable/);
    await tap("Retry");
    assert.equal(calls,4);
  }
  assert.match(text(),/Analysis complete/);
  assert.equal(checks,3);
});

for (const rejection of [...[400,404,409,410,413,422].map(status => () => new Response(null,{status})),
  () => Response.json({code:"review_dataset_changed"},{status:412})]) {
  test("unowned responses cannot erase the browser handle or pending control " + rejection().status, async t => {
    let unavailable = false;
    const controls = [];
    const {tap,text,window,storage} = await submitPreview(t,{},jobServer((action,body,result)=>{
      if (action === "start") Object.assign(result,{state:"running",records:[]});
      if (action === "pause") controls.push(body);
      if (unavailable) return rejection();
    }));
    await tap("White");
    const [key,raw] = [...storage][0];
    unavailable = true;
    await act(async()=>window.dispatchEvent(new window.Event("online")));
    assert.equal(storage.get(key),raw);
    unavailable = false;
    await act(async()=>window.dispatchEvent(new window.Event("online")));
    unavailable = true;
    await tap("Pause");
    assert.deepEqual(JSON.parse(storage.get(key)).pending.body,controls[0]);
    unavailable = false;
    await act(async()=>window.dispatchEvent(new window.Event("online")));
    assert.equal(controls.length,2);
    assert.deepEqual(controls[0],controls[1]);
    assert.match(text(),/Analysis paused/);
  });
}
