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
import { playerColor, scanPlan, scanTurns, terminalGap } from "./src/paste_review.js";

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

test("require confirmation, retain first and endgame independently and fence cancelled results", async () => {
  const end = "4k3/8/8/8/8/8/8/4K3 w - - 0 1";
  const before = new Chess().fen();
  const plan = scanPlan([before,before,before,end,end].map(fen=>({color:"w",before:fen,after:fen})), "white",{kind:"gap",ply:0});
  const calls = [];
  let last;
  const controller = new AbortController();
  await scanTurns(plan,{checked:0},async (ply,depth)=>{
    calls.push([ply,depth]);
    return ply===4 ? {mate:"allowed"} : {loss: [99,depth===12?110:95,100,15][ply]};
  },state=>{last=state;},controller.signal);
  assert.deepEqual(calls,[[0,12],[1,12],[1,20],[2,12],[2,20],[3,12],[4,12],[4,20]]);
  assert.equal(last.first.ply,2);
  assert.equal(last.ending.ply,4);
  await assert.rejects(scanTurns(plan,{checked:0},async()=>{controller.abort();return {loss:0};},assert.fail,controller.signal));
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
  return { Component, root, document, window };
}

test("mounted paste review keeps retry ungraded and discards a late evaluation", async t => {
  const {Component, root, document, window} = await mountGames(t);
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
      if (path === "/api/games/evaluate") return Response.json({ loss: 0 });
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
    if(path==="/api/games/evaluate") {
      assert.equal(JSON.parse(options.body).played,"c2c4");
      return new Promise(resolve=>{release=resolve;});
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
  await act(async()=>release(Response.json({loss:130})));
  assert.deepEqual(calls,["/api/games/preview-pgn","/api/settings","/api/games/preview","/api/games/evaluate",...Array(4).fill("/api/games/preview")]);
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
  const {Component, root, document, window} = await mountGames(t);
  const storage = new Map();
  Object.defineProperty(navigator, "locks", {configurable:true, value:{request:async (name, options, task) => task()}});
  t.after(() => { delete navigator.locks; });
  Object.defineProperty(window, "localStorage", { configurable:true, value:{
    getItem:key=>storage.get(key), setItem:(key,value)=>storage.set(key,value), removeItem:key=>storage.delete(key)
  }});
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

test("anonymous preview skips settings and one busy evaluation retries automatically", async t => {
  const calls = [];
  const {tap, text} = await submitPreview(t, {}, (path, options) => {
    if (path === "/api/settings") { calls.push("settings"); return Response.json({}); }
    calls.push(JSON.parse(options.body).played);
    return calls.length === 2 ? new Response(null,{status:503}) : Response.json({loss:0});
  });
  assert.deepEqual(calls, []);
  await tap("White");
  assert.match(text(), /Waiting for Stockfish.*1 of 2 checked/);
  assert.deepEqual(calls, ["g1f3","f1b5"]);
  await act(async () => new Promise(resolve => setTimeout(resolve, 1100)));
  assert.deepEqual(calls, ["g1f3","f1b5","f1b5"]);
  assert.match(text(), /Analysis complete/);
});

test("one deadline spans quick and deep evaluations and fences late scores", async t => {
  let now = Date.now();
  t.mock.method(Date, "now", () => now);
  const calls = [];
  const {tap, text} = await submitPreview(t, {white:"Me"}, (path, options) => {
    if (path === "/api/settings") return Response.json({lichess:"Me"});
    calls.push(JSON.parse(options.body).depth);
    now += 61000;
    return Response.json({loss:150,best:"d2d4"});
  });
  assert.deepEqual(calls,[12,20]);
  assert.match(text(), /Analysis incomplete.*0 of 2 checked/);
  assert.doesNotMatch(text(), /150 cp/);
  await tap("Resume");
  assert.deepEqual(calls,[12,20,20,12]);
});

test("a busy engine waits between retries and the opening remains playable", async t => {
  let attempts = 0;
  const {text} = await submitPreview(t, {white:"Me"}, (path) => {
    if (path === "/api/settings") return Response.json({lichess:"Me"});
    assert.equal(path, "/api/games/evaluate");
    attempts++;
    return new Response(null, {status:503});
  });
  assert.match(text(), /What do you play/);
  assert.match(text(), /Waiting for Stockfish.*Pause/);
  assert.equal(attempts, 1);
});
for (const replace of [false, true]) test("expiry fences held evaluation through Resume and visibility, replace game " + replace, async t => {
  const original = globalThis.setTimeout;
  let expire, release, request;
  t.mock.method(globalThis, "setTimeout", (fn, ms, ...args) => {
    if (ms === 120_000) { expire = fn; return; }
    return original(fn, ms, ...args);
  });
  const moves = [];
  const {tap, text, document, window} = await submitPreview(t, {white:"Me"}, (path, options) => {
    if (path === "/api/settings") return Response.json({lichess:"Me"});
    moves.push(JSON.parse(options.body).played);
    if (moves.length > 1) return Response.json({loss:0});
    request = options.signal;
    return new Promise(resolve => { release = resolve; });
  });
  assert.equal(typeof expire, "function");
  await act(async () => expire());
  assert.ok(request.aborted);
  assert.match(text(), /Analysis incomplete.*Resume/);
  await tap("Resume");
  assert.deepEqual(moves, ["g1f3"]);
  if (replace) {
    await tap("New game");
    await act(async () => {
      const field = document.querySelector("textarea");
      field.value = "1.e4 e5 2.Nf3 Nc6 3.Bb5 *";
      field.dispatchEvent(new window.Event("input", {bubbles:true}));
    });
    await act(async () => document.querySelector("form").dispatchEvent(new window.Event("submit", {bubbles:true})));
    assert.match(text(), /Analysis incomplete.*Resume/);
  }
  for (const hidden of [true, false, true, false]) {
    await act(async () => {
      Object.defineProperty(document, "hidden", {value:hidden, configurable:true});
      document.dispatchEvent(new window.Event("visibilitychange"));
    });
  }
  const resume = () => [...document.querySelectorAll("button")].find(b => b.textContent === "Resume");
  assert.ok(resume().disabled);
  assert.deepEqual(moves, ["g1f3"]);
  await act(async () => release(Response.json({loss:150})));
  assert.match(text(), /0 of 2 checked/);
  assert.equal(resume().disabled, false);
  await tap("Resume");
  assert.deepEqual(moves, ["g1f3", "g1f3", "f1b5"]);
  assert.match(text(), /Analysis complete/);
});

test("4 of 21 survives pause, visibility, offline and reopening mid-confirmation", async t => {
  const moves = Array.from({length:43}, (_, i) => ["g1f3","g8f6","f3g1","f6g8"][i%4]);
  const calls = [], held = [];
  let resume = false;
  const {tap, text, storage} = await submitPreview(t, {}, (path, options) => {
    assert.equal(path,"/api/games/evaluate");
    const {moves, depth} = JSON.parse(options.body);
    calls.push([moves.length, depth]);
    if (depth === 20 && !resume) return new Promise((resolve,reject) => {
      held.push({resolve,signal:options.signal});
      options.signal.addEventListener("abort", () => reject(options.signal.reason), {once:true});
    });
    return Response.json({loss:moves.length === 10 ? 130 : 0, best:"b1c3",mate:null,
      bestScore:{kind:"centipawns",white:130},playedScore:{kind:"centipawns",white:0},
      secondScore:{kind:"centipawns",white:0}});
  }, {fen:new Chess().fen(), moves});
  await tap("White");
  assert.match(text(), /depth 20.*4 of 21 checked/);
  await tap("Pause");
  assert.ok(held[0].signal.aborted);
  assert.match(text(), /Analysis paused/);
  await act(async()=>held[0].resolve(Response.json({loss:0})));
  await tap("Resume");
  const hide = value => act(async()=>{
    Object.defineProperty(document, "hidden", {value, configurable:true});
    document.dispatchEvent(new window.Event("visibilitychange"));
  });
  await hide(true);
  assert.ok(held[1].signal.aborted);
  await hide(false);
  const connection = online => act(async()=>{
    window.dispatchEvent(new window.Event(online ? "online" : "offline"));
  });
  await connection(false);
  assert.match(text(), /Offline/);
  await connection(true);
  assert.equal(held.length,4);
  await tap("Back to Games");
  assert.ok(held[3].signal.aborted);
  await tap("Review a game");
  resume = true;
  await tap("Resume review");
  assert.match(text(), /Analysis complete.*21 of 21 checked/);
  assert.match(text(), /130 cp/);
  assert.deepEqual(calls.filter(([,d])=>d===12).map(([ply])=>ply),Array.from({length:21},(_,i)=>2*i+2));
  assert.deepEqual(calls.filter(([,d])=>d===20),Array(5).fill([10,20]));
  await tap("New game");
  await tap("Resume review");
  assert.match(text(), /130 cp/);
  assert.equal(calls.length,26);
  await tap("New game");
  await tap("Clear review");
  assert.equal(storage.size,0);
  assert.doesNotMatch(text(), /Resume review/);
});

test("skip persistent gaps, preserve later findings and retry only missing scores", async t => {
  const calls = [];
  let ok = false;
  const {tap,text} = await submitPreview(t, {}, (path, options) => {
    const {played,depth} = JSON.parse(options.body);
    calls.push([played,depth]);
    if (!ok && played === "g1f3") return new Response(null,{status:504});
    return Response.json({loss:played === "g1f3" ? 200 : 120,best:"d2d4"});
  });
  await tap("White");
  assert.match(text(), /earlier moves pending.*120 cp/);
  assert.match(text(), /Analysis incomplete.*1 of 2 checked.*Resume/);
  assert.doesNotMatch(text(),/No mistake found/);
  ok = true;
  await tap("Resume");
  assert.match(text(), /First mistake.*200 cp/);
  assert.match(text(), /Analysis complete/);
  assert.deepEqual(calls,[["g1f3",12],["f1b5",12],["f1b5",20],["g1f3",12],["g1f3",12],["g1f3",20]]);
});

test("expired and changed repertoire checkpoints cannot supply completed work", async t => {
  let count = 0;
  const {tap,storage,text} = await submitPreview(t, {}, () => {
    count++;
    return Response.json({loss:0});
  });
  await tap("White");
  const [key, raw] = [...storage][0];
  storage.set(key,JSON.stringify({...JSON.parse(raw),boundary:"changed"}));
  await tap("New game");
  await tap("Resume review");
  assert.equal(count,4);
  await tap("New game");
  storage.set(key,JSON.stringify({...JSON.parse(raw),expires:1}));
  await tap("Resume review");
  assert.match(text(),/expired/);
  assert.equal(storage.size,0);
});

test("a late timer on a visible sleeping page recovers without a visibility event", async t => {
  let now = Date.now(), wake;
  t.mock.method(Date,"now",()=>now);
  const original = globalThis.setTimeout;
  t.mock.method(globalThis,"setTimeout",(fn,ms,...args)=>{
    if (ms === 120000) { wake = fn; return; }
    return original(fn,ms,...args);
  });
  const moves = [];
  const {tap,text} = await submitPreview(t,{},(path,options)=>{
    moves.push(JSON.parse(options.body).played);
    if (moves.length === 2) return new Promise((_,reject)=>{
      options.signal.addEventListener("abort",()=>reject(options.signal.reason),{once:true});
    });
    return Response.json({loss:0});
  });
  await tap("White");
  now += 180000;
  await act(async()=>wake());
  assert.match(text(),/Analysis complete/);
  assert.deepEqual(moves,["g1f3","f1b5","f1b5"]);
});

for (const action of ["clear","replace","replace during lookup","clear after progress","clear after replacement"]) test("an older mounted review cannot undo " + action, async t => {
  let release, stalled = action === "replace during lookup";
  const {tap, Component, document, window, storage} = await submitPreview(t,{},()=>{
    if (!release) return new Promise(resolve => { release = resolve; });
    return Response.json({loss:0});
  }, undefined, input => input.color === "black" && stalled ? new Promise(() => {}) : null);
  await tap("White");
  const old = [...storage.values()][0];
  assert.ok(old);
  const other = document.createElement("div");
  document.body.append(other);
  const root = createRoot(other);
  t.after(async()=>{await act(async()=>root.unmount());});
  await act(async()=>root.render(createElement(Component,{sounds:{play(){}}})));
  const click = label => act(async()=>[...other.querySelectorAll("button")].find(b=>b.textContent.trim()===label).click());
  await click("Review a game");
  if (action.startsWith("clear after")) {
    await act(async()=>release(Response.json({loss:0})));
    assert.notEqual([...storage.values()][0],old);
    if (action === "clear after replacement") {
      await tap("Playing as white · Change side");
      await tap("Black");
      const replacement = [...storage.values()][0];
      assert.equal(JSON.parse(replacement).color,"black");
      await click("Clear review");
      assert.equal([...storage.values()][0],replacement);
      assert.match(other.textContent,/latest review changed/);
    }
    await click("Clear review");
    assert.equal(storage.size,0);
    assert.doesNotMatch(other.textContent,/Clear review|latest review changed|Could not clear/);
    return;
  }
  if (action === "clear") await click("Clear review");
  else {
    await act(async()=>{
      const field = other.querySelector("textarea");
      field.value = "1.e4 e5 2.Nf3 Nc6 3.Bb5 *";
      field.dispatchEvent(new window.Event("input",{bubbles:true}));
    });
    await act(async()=>other.querySelector("form").dispatchEvent(new window.Event("submit",{bubbles:true})));
    await click("Black");
  }
  const expected = [...storage.values()];
  if (action === "clear") assert.deepEqual(expected,[]);
  else assert.equal(JSON.parse(expected[0]).color,"black");
  await act(async()=>release(Response.json({loss:0})));
  assert.match(document.querySelector("main").textContent,/Analysis complete.*could not be saved/);
  assert.deepEqual([...storage.values()],expected);
  if (stalled) {
    assert.match(other.textContent,/Finding the first departure/);
    stalled = false;
    await click("Back to Games");
    await click("Review a game");
    await click("Resume review");
    assert.match(other.textContent,/Playing as black.*Analysis complete/);
    assert.equal(JSON.parse([...storage.values()][0]).records.filter(r=>r.done).length,2);
  }
});
import { loadReview, reviewWriter, restoreRecords, saveReview, forgetReview } from "./src/paste_checkpoint.js";
import { scanRules } from "./src/paste_review.js";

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
  const save = (writer, records) => saveReview("x", route, "white", book, records, writer);
  const restore = (saved, side = "white", boundary = book) =>
    restoreRecords(saved, saved.route, side, boundary, plan, history);
  return { values, locks, open, save, restore, book, route };
}

test("review storage serializes simultaneous owners, coalesces writes and fences replacement and clear", async t => {
  const { values, locks, open, save, restore, route } = checkpointFixture(t);
  const other = reviewWriter("x",null,route,"white");
  await other.pending;
  let run;
  const request = locks.request;
  locks.request = (_, {signal}, execute) => new Promise(resolve => {
    assert.ok(signal instanceof AbortSignal);
    run = () => resolve(execute());
  });
  const old = reviewWriter("x",null,route,"white");
  const first = old.pending;
  const final = save(old, [{confirm:true}]);
  assert.equal(first, final);
  run();
  assert.ok(await final);
  locks.request = request;
  assert.equal(await save(other, []), false);
  const saved = open();
  assert.doesNotMatch(saved.raw,/secret/);
  assert.deepEqual(restore(saved), [{confirm:true}]);
  assert.ok(await save(old,[{done:true}]));
  assert.equal(await forgetReview("x",{raw:saved.raw}),false);
  const resumed = reviewWriter("x", open());
  assert.ok(await save(resumed, [{done:true}]));
  assert.equal(await save(old, []), false);
  assert.deepEqual(restore(saved), []);
  assert.equal(await forgetReview("x", saved), false);
  assert.ok(await forgetReview("x", open()));
  assert.equal(await save(resumed, [{done:true},{done:true}]), false);
  assert.equal(values.size, 0);
  delete locks.request;
  assert.equal(await save(reviewWriter("x",null,route,"white"), []), false);
});

test("resume checks the rules, side, book revision, legal alternatives and score payload", async t => {
  const { values, open, save, restore, book, route } = checkpointFixture(t);
  const cp = white => ({kind:"centipawns",white});
  const hit = {loss:scanRules.loss,best:"d2d4",mate:null,bestScore:cp(scanRules.loss),playedScore:cp(0),secondScore:cp(0)};
  const records = [{done:true,hit},{confirm:true}];
  assert.ok(await save(reviewWriter("x",null,route,"white"),records));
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

test("two slow confirmations cannot starve later moves across reopening and Resume", async t => {
  let now = Date.now(), healthy = false;
  t.mock.method(Date, "now", () => now);
  const calls = [];
  const moves = ["e2e4","e7e5","g1f3","b8c6","f1b5","a7a6","b5a4","g8f6","e1g1"];
  const {tap,text} = await submitPreview(t, {}, (path, options) => {
    assert.equal(path,"/api/games/evaluate");
    const {moves,depth} = JSON.parse(options.body);
    const ply = moves.length;
    calls.push([ply,depth]);
    if (depth === 20 && ply <= 4 && !healthy) {
      now += 65000;
      return new Response(null,{status:504});
    }
    const cp = white => ({kind:"centipawns",white});
    return Response.json({loss:ply === 8 ? 0 : 130, best:"d2d4", mate:null,
      bestScore:cp(130),playedScore:cp(0),secondScore:cp(0)});
  }, {fen:new Chess().fen(), moves});
  await tap("White");
  assert.match(text(),/Analysis incomplete.*0 of 4 checked/);
  assert.deepEqual(calls,[[2,12],[2,20],[4,12],[4,20]]);
  await tap("Back to Games");
  await tap("Review a game");
  await tap("Resume review");
  assert.match(text(),/earlier moves pending.*130 cp/);
  assert.match(text(),/Analysis incomplete.*2 of 4 checked/);
  healthy = true;
  await tap("Resume");
  assert.match(text(),/Analysis complete.*4 of 4 checked/);
  assert.match(text(),/First mistake.*Nf3/);
  assert.deepEqual(calls.filter(([,depth])=>depth === 12).map(([ply])=>ply),[2,4,6,8]);
  assert.equal(calls.filter(([ply,depth])=>ply === 6 && depth === 20).length,1);
});

test("reselecting the same side keeps verified checks, pasting anew starts fresh", async t => {
  let calls = 0;
  const {tap,document,window,text} = await submitPreview(t, {}, () => {
    calls++;
    return Response.json({loss:0});
  });
  await tap("White");
  assert.equal(calls,2);
  await tap("Playing as white · Change side");
  await tap("White");
  assert.equal(calls,2);
  assert.match(text(), /Analysis complete/);
  await tap("New game");
  await act(async()=>{
    const field = document.querySelector("textarea");
    field.value = "1.e4 e5 2.Nf3 Nc6 3.Bb5 *";
    field.dispatchEvent(new window.Event("input",{bubbles:true}));
  });
  await act(async()=>document.querySelector("form").dispatchEvent(new window.Event("submit",{bubbles:true})));
  await tap("White");
  assert.equal(calls,4);
});

test("only a successful Stockfish stage renews review expiry across failures and completed reopens", async t => {
  let now = Date.now(), attempts = 0;
  t.mock.method(Date, "now", () => now);
  const day = 86400000;
  const {tap, storage, text} = await submitPreview(t, {}, (path, options) => {
    attempts++;
    now += 100;
    if (attempts === 1) return Response.json({loss:130});
    if (attempts <= 5) return new Response(null, {status:504});
    return Response.json({loss:0});
  });
  const expiry = () => JSON.parse([...storage.values()][0]).expires;
  const started = now;
  await tap("White");
  assert.match(text(), /Analysis incomplete/);
  assert.equal(expiry(),started + 100 + day);
  now += 10000;
  await tap("Resume");
  assert.match(text(), /Analysis complete/);
  const expires = now + day;
  assert.equal(expiry(),expires);
  await tap("New game");
  now = expires - 1;
  await tap("Resume review");
  assert.match(text(), /Analysis complete/);
  assert.equal(expiry(),expires);
  await tap("New game");
  now = expires;
  await tap("Resume review");
  assert.match(text(),/expired/);
  assert.equal(storage.size,0);
});

test("retained lookup recovers on return and reconnect, fences stale sides and stops after success", async t => {
  const calls = [];
  let stale, held;
  const {tap, text, document, window} = await submitPreview(t, {}, () => Response.json({loss:0}),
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
  const {tap, text, window} = await submitPreview(t, {}, () => {
    checks++;
    return Response.json({loss:0});
  }, undefined, (_,signal) => {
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
  assert.equal(checks,2);
});

test("comparison retries exhaust after 1/2/4 seconds and cannot outlive the shared deadline", async t => {
  let now = Date.now(), calls = 0;
  t.mock.method(Date,"now",()=>now);
  const delays = [];
  const {tap,text} = await submitPreview(t,{},()=>Response.json({loss:0}),undefined,()=>{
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
  const {tap,text} = await submitPreview(t,{},()=>{
    checks++;
    return Response.json({loss:0});
  },undefined,()=>{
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
  assert.equal(checks,2);
});
