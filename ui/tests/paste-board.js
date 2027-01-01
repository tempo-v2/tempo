import assert from "node:assert/strict";
import { test } from "node:test";
import { Chess } from "chess.js";
import { act, createElement } from "react";
import { playBoardMove } from "../board-fixture.js";
import { playerColor, scanPlan, scanState, terminalGap } from "../src/paste_review.js";
import { mountGames, submitPreview, jobServer } from "./paste-fixture.js";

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

test("mounted paste review allows free branches and discards a late evaluation", async t => {
  const {Component, root, document, window, storage} = await mountGames(t);
  const calls = [];
  const lookups = [], analysis = [];
  let release, repeated, command, withheld = false;
  t.mock.method(globalThis,"fetch",async(path,options)=>{
    if (path === "/api/games/jobs" || path === "/api/games") return Response.json([]);
    if (path === "/api/context") return Response.json({dataset:"demo"});
    if (String(path).startsWith("/api/openings/") || String(path).startsWith("https://explorer.lichess.org/masters")) {
      analysis.push([String(path).split("?")[0], options.body && JSON.parse(options.body)]);
      return Response.json({status:"empty",kind:"empty",moves:[]});
    }
    calls.push(path);
    if(path==="/api/settings") return Response.json({lichess:"learner"});
    if (repeated) {
      if (path === "/api/games/preview-pgn") return Response.json({ white: "Learner", route: repeated });
      if (path === "/api/games/preview") return Response.json({ ply: repeated.moves.length - (repeated.moves.at(-1) === "e2e4" ? 2 : 1), kind: "gap", answers: [] });
      if (path === "/api/games/review/start") return Response.json({command:JSON.parse(options.body).command, state:"complete",records:[{done:true}]});
    }
    if(path==="/api/games/preview-pgn") return Response.json({white:"Learner",route:{fen:new Chess().fen(),moves:["d2d4","d7d5","c2c4"]}});
    if(path==="/api/games/preview") {
      const body = JSON.parse(options.body);
      if (body.response) lookups.push(body.response);
      if (withheld) return Response.json({ kind: "unavailable" });
      return Response.json({ revision: "v1", ply: 0, kind: "miss", answers: body.response ? ["e2e4"] : [] });
    }
    if(path==="/api/games/review/start") {
      command = JSON.parse(options.body).command;
      assert.deepEqual(JSON.parse(options.body).moves,["d2d4","d7d5","c2c4"]);
      return new Promise(resolve=>{release=()=>resolve(Response.json({command:JSON.parse(options.body).command,state:"complete",records:[{done:true}]}));});
    }
    if (path === "/api/games/review/status") return Response.json({ command, state: "complete", records: [{done:true}] });
    throw new Error(path);
  });
  await act(async()=>root.render(createElement(Component,{dataset:"demo",sounds:{play(){},cancel(){}}})));
  const tap = label => act(async()=>[...document.querySelectorAll("button")].find(b=>b.textContent===label).click());
  await tap("Review a game");
  const field=document.querySelector("textarea");
  await act(async()=>{field.value="1. d4 d5 2. c4 *";field.dispatchEvent(new window.Event("input",{bubbles:true}));});
  await act(async()=>document.querySelector("form").dispatchEvent(new window.Event("submit",{bubbles:true})));
  assert.match(document.body.textContent,/Repertoire response/);
  assert.doesNotMatch(document.body.textContent,/In book e4/);
  const move = uci => act(async () => {
    playBoardMove(window, document.querySelector('[aria-label="Interactive chessboard"]'), uci);
    await new Promise(resolve => setTimeout(resolve, 20));
  });
  await move("d2d4");
  assert.match(document.querySelector('[aria-label="Interactive chessboard"]').dataset.fen,/ b /);
  await tap("Return to position");
  await move("e2e4");
  assert.doesNotMatch(document.body.textContent,/Try another move|Correct|What do you play|Reveal answer|Try again/);
  assert.deepEqual(lookups, []);
  await tap("Return to position");
  await tap("Show repertoire moves");
  assert.match(document.body.textContent,/In book e4/);
  withheld = true;
  await act(async () => {
    Object.defineProperty(document, "hidden", {value:true, configurable:true});
    document.dispatchEvent(new window.Event("visibilitychange"));
    Object.defineProperty(document, "hidden", {value:false, configurable:true});
    document.dispatchEvent(new window.Event("visibilitychange"));
  });
  assert.doesNotMatch(document.body.textContent, /In book e4/);
  assert.ok(document.querySelector('[aria-label="Game moves"]'));
  assert.match(document.body.textContent, /Checking report/);
  assert.ok(![...document.querySelectorAll("button")].some(b => b.textContent === "Show repertoire moves"));
  await act(async () => release());
  assert.doesNotMatch(document.body.textContent, /In book e4/);
  await tap("Show repertoire moves");
  assert.match(document.body.textContent, /unavailable/i);
  assert.doesNotMatch(document.body.textContent, /In book e4/);
  // The original repertoire is unavailable. Free analysis follows the displayed branch.
  await move("g1f3");
  await tap("Analyze");
  assert.match(document.body.textContent, /Hide analysis/);
  await act(() => new Promise(resolve => setTimeout(resolve, 180)));
  const branch = new Chess();
  branch.move("Nf3");
  assert.deepEqual(analysis.map(([path])=>path).sort(), [
    "/api/openings/engine-moves","/api/openings/explorer","/api/openings/maia","https://explorer.lichess.org/masters"
  ]);
  assert.equal(analysis.find(([path])=>path.endsWith("engine-moves"))[1].fen, branch.fen());
  assert.deepEqual(analysis.find(([path])=>path.endsWith("maia"))[1].moves, ["g1f3"]);
  assert.doesNotMatch(document.body.textContent, /In book e4/);
  await tap("Return to position");
  await tap("Analyze");
  assert.match(document.body.textContent, /Hide analysis/);
  assert.doesNotMatch(document.body.textContent, /In book e4/);
  await tap("New game");
  assert.deepEqual(calls,["/api/games/preview-pgn","/api/settings","/api/games/preview","/api/games/review/start","/api/games/preview","/api/games/review/status","/api/games/preview"]);
  assert.deepEqual(lookups, Array(2).fill({revision:"v1",ply:0}));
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

test("a pasted mistake opens with the best move and explicit card creation", async t => {
  const score = {kind:"centipawns",white:150};
  const {tap,text,document} = await submitPreview(t,{},jobServer((action,body,result)=>{
    result.records[0].hit = {best:"f1c4",loss:150,bestScore:score,playedScore:{...score,white:0}};
  }));
  await tap("White");
  await act(async()=>[...document.querySelectorAll("button")].find(b=>b.textContent.startsWith("First mistake")).click());
  assert.match(text(), /Review the mistake.*Best Bc4.*Create card/);
  assert.doesNotMatch(text(), /What do you play|Reveal answer|Try again/);
});
