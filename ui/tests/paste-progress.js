import assert from "node:assert/strict";
import { test } from "node:test";
import { Chess } from "chess.js";
import { act } from "react";
import { jobServer, submitPreview } from "./paste-fixture.js";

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
    assert.match(text(),/Repertoire response/);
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
