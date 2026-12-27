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

test("mounted paste review keeps retry ungraded and discards a late evaluation", async t => {
  const { document, window } = parseHTML("<html><body><main></main></body></html>");
  t.after(installBoardGeometry(window));
  window.matchMedia = () => ({matches:true});
  Object.assign(globalThis,{document,window,IS_REACT_ACT_ENVIRONMENT:true});
  globalThis.requestAnimationFrame = callback => setTimeout(callback,0);
  globalThis.cancelAnimationFrame = clearTimeout;
  const root = createRoot(document.querySelector("main"));
  t.after(async()=>{await act(async()=>root.unmount());});
  const Component = await reviewComponent();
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
  assert.deepEqual(calls,["/api/settings","/api/games/preview-pgn","/api/games/preview","/api/games/evaluate",...Array(4).fill("/api/games/preview")]);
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
