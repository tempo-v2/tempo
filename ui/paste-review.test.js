import assert from "node:assert/strict";
import { test } from "node:test";
import { act } from "react";
import { jobServer, submitPreview } from "./tests/paste-fixture.js";

// Keep every mounted case in the existing boundary command.
import "./tests/paste-board.js";
import "./tests/paste-lookup.js";
import "./tests/paste-legacy.js";
import "./tests/paste-progress.js";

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
