import assert from "node:assert/strict";
import { test } from "node:test";
import { act } from "react";
import { jobServer, submitPreview } from "./paste-fixture.js";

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
  assert.equal(calls.length,6);
  await act(async()=>stale.resolve(Response.json({kind:"unsupported"})));
  assert.equal(calls.length,7);
  await tap("Playing as white · Change side");
  assert.ok(held.signal.aborted);
  await tap("Black");
  await act(async()=>{
    fire("online"); hide(true); hide(false); fire("pageshow");
    assert.equal(calls.length,7);
    held.resolve(Response.json({kind:"unsupported"}));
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
  assert.equal(calls,2);
  await act(async()=>held.resolve(Response.json({kind:"unsupported"})));
  assert.equal(calls,3);
  await act(async()=>{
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

for (const initial of ["start", "status", "preview"]) test("mounted paste protects " + initial + " and resumes the same game", async t => {
  let blocked = initial !== "status";
  const calls = [];
  const {tap, text, storage, window, document} = await submitPreview(t, {}, jobServer((action, _, job) => {
    calls.push(action);
    if (blocked) return Response.json({...job, withheld:true, records:undefined, boundary:undefined});
    job.records = [{done:true,hit:{loss:230,best:"d2d4"}},{done:true}];
  }), undefined, () => blocked && initial === "preview" ?
    Response.json({kind:"unavailable",ply:0,answers:[],revision:"v1",withheld:true}) : null);
  const change = hidden => act(async () => {
    Object.defineProperty(document, "hidden", {value:hidden, configurable:true});
    document.dispatchEvent(new window.Event("visibilitychange"));
  });
  await tap("White");
  if (initial === "status") {
    assert.match(text(), /230 cp/);
    await change(true);
    assert.doesNotMatch(text(), /230 cp|Repertoire miss/);
    blocked = true;
    await change(false);
  }
  if (initial !== "preview") assert.ok(JSON.parse([...storage.values()][0]).command);
  else assert.deepEqual(calls, []);
  assert.match(text(), /finish.*Study/i);
  assert.doesNotMatch(text(), /230 cp|Repertoire miss/);
  assert.ok(document.querySelector('[aria-label="Game moves"]'));
  if (initial === "start") {
    await tap("New game");
    await tap("Resume review");
    assert.match(text(), /finish.*Study/i);
  }
  blocked = false;
  await change(true);
  await change(false);
  assert.match(text(), /230 cp/);
  assert.equal(calls.filter(action => action === "start").length, 1);
});

function studyHints(t) {
  const listeners = new Set();
  const original = globalThis.BroadcastChannel;
  globalThis.BroadcastChannel = class {
    constructor(name) { if (name === "tempo-opening-disclosure") listeners.add(this); }
    close() { listeners.delete(this); }
  };
  t.after(() => { globalThis.BroadcastChannel = original; });
  const signal = () => act(async () => { for (const listener of listeners) listener.onmessage?.({data:null}); });
  return { listeners, signal };
}

for (const stage of ["fetch", "decode"]) test("Study hints wait for physical preview " + stage, async t => {
  const { signal } = studyHints(t);
  let release, first, previews = 0;
  const jobs = [];
  const {tap, text} = await submitPreview(t, {}, jobServer(action => { jobs.push(action); }), undefined, (_, request) => {
    if (++previews > 1) return Response.json({kind:"miss", ply:0, revision:"v2", answers:[]});
    first = request;
    const held = new Promise(resolve => { release = resolve; });
    return stage === "fetch" ? held.then(() => Response.json({kind:"unsupported"})) :
      { ok:true, json:() => held.then(() => ({kind:"unsupported"})) };
  });
  await tap("White");
  for (let i = 0; i < 6; i++) await signal();
  assert.ok(first.aborted);
  assert.equal(previews, 1);
  assert.deepEqual(jobs, []);
  await act(async () => release());
  assert.equal(previews, 2);
  assert.deepEqual(jobs, ["start"]);
  assert.match(text(), /Repertoire miss/);
});

test("preview admission includes suspended time in the comparison deadline", async t => {
  const { signal } = studyHints(t);
  let now = Date.now(), release, previews = 0;
  t.mock.method(Date, "now", () => now);
  const {tap, text} = await submitPreview(t, {}, jobServer(), undefined, () => {
    if (++previews === 1) return new Promise(resolve => { release = () => resolve(Response.json({kind:"unsupported"})); });
  });
  await tap("White");
  await signal();
  now += 16000;
  await act(async () => release());
  assert.equal(previews, 1);
  assert.match(text(), /comparison unavailable/);
  await tap("Retry");
  assert.equal(previews, 2);
  assert.match(text(), /Repertoire miss/);
});

test("aborted status decode releases the journal lock for Clear", async t => {
  const { signal } = studyHints(t);
  let release, locked = false;
  const calls = [];
  const {tap, storage} = await submitPreview(t, {}, jobServer((action, _, job) => {
    calls.push(action);
    if (action === "status") return { ok:true, json:() => new Promise(resolve => { release = () => resolve(job); }) };
  }));
  navigator.locks.request = async (_, options, task) => {
    if (locked) throw new DOMException("busy", "TimeoutError");
    locked = true;
    try { return await task(); } finally { locked = false; }
  };
  await tap("White");
  for (let i = 0; i < 6; i++) await signal();
  await tap("New game");
  await tap("Clear review");
  assert.deepEqual(calls, ["start","status","clear"]);
  await act(async () => release());
  assert.equal(JSON.parse([...storage.values()][0]).cleared, true);
});

test("Study invalidation fences a late status without overlapping deliveries or restarting analysis", async t => {
  const { signal, listeners } = studyHints(t);
  let held;
  const calls = [];
  const {tap, text} = await submitPreview(t, {}, jobServer((action, _, job, options) => {
    calls.push(action);
    if (calls.length === 2) return new Promise(resolve => {
      held = { signal:options.signal, release:() => resolve(Response.json(job)) };
    });
    if (calls.length === 3) return Response.json({...job, withheld:true, records:undefined, boundary:undefined});
  }));
  await tap("White");
  assert.match(text(), /Repertoire miss/);
  await signal();
  assert.doesNotMatch(text(), /Repertoire miss/);
  await signal();
  assert.equal(held.signal.aborted, true);
  assert.deepEqual(calls, ["start","status"]);
  await act(async () => held.release());
  assert.match(text(), /Finish.*Study/);
  await signal();
  assert.match(text(), /Repertoire miss/);
  assert.deepEqual(calls, ["start","status","status","status"]);
  await tap("Back to Games");
  assert.equal(listeners.size, 0);
});

for (const stage of ["fetch", "decode"]) test("side change waits for physical response " + stage, async t => {
  const calls = [], starts = [];
  let release, first, peak = 0, active = 0;
  const {tap, text} = await submitPreview(t, {}, jobServer((action, body) => {
    if (action === "start") starts.push(body.color);
  }), undefined, ({color, response}, signal) => {
    calls.push([color, Boolean(response)]);
    peak = Math.max(peak, ++active);
    if (!response) {
      active--;
      return Response.json({kind:"miss", ply:color === "white" ? 0 : 1, revision:"v1", answers:[]});
    }
    first = signal;
    const answer = {kind:"miss", ply:0, revision:"v1", answers:["d2d4"]};
    const hold = () => new Promise(resolve => { release = () => { active--; resolve(answer); }; });
    return stage === "fetch" ? hold().then(value => Response.json(value)) : {ok:true, json:hold};
  });
  await tap("White");
  await tap("Show repertoire moves");
  await tap("Playing as white · Change side");
  assert.ok(first.aborted);
  await tap("Black");
  const before = calls.slice();
  const jobs = starts.slice();
  await act(async () => release());
  assert.equal(peak, 1);
  assert.deepEqual(before, [["white",false],["white",true]]);
  assert.deepEqual(jobs, ["white"]);
  assert.deepEqual(calls, [...before,["black",false]]);
  assert.deepEqual(starts, ["white","black"]);
  assert.match(text(), /Playing as black.*Repertoire response/);
  assert.doesNotMatch(text(), /In book d4/);
});

test("Repertoire lookup retry includes admission in its six-second budget", async t => {
  let now = Date.now(), expire, release, attempts = 0;
  t.mock.method(Date, "now", () => now);
  const {tap, text} = await submitPreview(t, {}, jobServer(), undefined, ({response}) => {
    if (!response) return;
    const answer = {kind:"miss", ply:0, revision:"v1", answers:["d2d4"]};
    if (++attempts === 1) return new Promise(resolve => { release = () => resolve(Response.json(answer)); });
    return Response.json(answer);
  });
  const original = globalThis.setTimeout;
  t.mock.method(globalThis, "setTimeout", (fn, ms, ...args) => {
    if (ms === 6000) expire = fn;
    return original(fn, ms, ...args);
  });
  await tap("White");
  await tap("Show repertoire moves");
  await act(async () => expire());
  assert.match(text(), /Answer unavailable/);
  await tap("Show repertoire moves");
  assert.match(text(), /Checking repertoire/);
  now += 6100;
  await act(async () => release());
  assert.equal(attempts, 1);
  assert.match(text(), /Answer unavailable/);
  await tap("Show repertoire moves");
  assert.equal(attempts, 2);
  assert.match(text(), /In book d4/);
});
