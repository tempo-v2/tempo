import assert from "node:assert/strict";
import { test } from "node:test";
import { Chess } from "chess.js";
import { act } from "react";
import { loadReview, restoreRecords } from "../src/paste_checkpoint.js";
import { scanPlan, scanRules } from "../src/paste_review.js";
import { jobServer, submitPreview } from "./paste-fixture.js";

const legacy = "tempo.paste.v1.demo", journal = "tempo.paste.v2.demo";

test("a confirmed fresh Start ignores denied legacy cleanup without reconnecting", async t => {
  const calls = [], accesses = [];
  let start;
  const {tap,window,storage,text} = await submitPreview(t,{},jobServer((action,body)=>{
    calls.push(action);
    if (action === "start") start = body;
  }));
  t.mock.timers.enable({apis:["setTimeout"]});
  for (const method of ["getItem","removeItem"]) {
    const original = window.localStorage[method];
    t.mock.method(window.localStorage,method,key=>{
      if (key === legacy) {
        accesses.push(method);
        throw new Error("legacy storage denied");
      }
      return original(key);
    });
  }
  await tap("White");
  const {browser,review,command} = start;
  assert.deepEqual(JSON.parse(storage.get(journal)),{browser,review,command});
  const complete = /Analysis complete.*2 of 2 checked/.test(text());
  await act(async()=>t.mock.timers.tick(15000));
  assert.deepEqual({complete,calls,accesses},{complete:true,calls:["start","status"],accesses:[]});
});

function legacyCheckpoint(expires) {
  const route = {fen:new Chess().fen(),moves:["e2e4","e7e5","g1f3","b8c6","f1b5"],name:"secret"};
  return JSON.stringify({route,color:"white",expires,
    records:[{done:true},{confirm:true}],boundary:JSON.stringify(["miss",0,"v1",scanRules])});
}

function competingReview(state, address = {browser:crypto.randomUUID(),review:crypto.randomUUID()}) {
  const {browser,review} = address;
  const prior = {browser,review,command:crypto.randomUUID()};
  if (state === "confirmed") return JSON.stringify(prior);
  if (state === "cleared") return JSON.stringify({browser,review,cleared:true});
  const body = {dataset:"demo",browser,review,command:crypto.randomUUID(),issued:Date.now()};
  return JSON.stringify({browser,review,pending:{action:"clear",body,prior}});
}

function observeWrites(t,window) {
  const set = t.mock.method(window.localStorage,"setItem");
  const remove = t.mock.method(window.localStorage,"removeItem");
  return () => set.mock.callCount() + remove.mock.callCount();
}

for (const state of ["confirmed","pending","cleared"]) {
  test("legacy Resume cannot adopt an intervening " + state + " review", async t => {
    const calls = [];
    const {tap,window,storage,text} = await submitPreview(t,{},(path,options)=>{
      calls.push(path.split("/").pop());
      const body = JSON.parse(options.body);
      return Response.json({...body,state:path.endsWith("/clear") ? "cleared" : "complete"});
    });
    const raw = legacyCheckpoint(Date.now()+50000), newer = competingReview(state);
    storage.set(legacy,raw);
    await tap("New game");
    const writes = observeWrites(t,window);
    t.mock.method(window.localStorage,"getItem",key=>{
      if (key === legacy && !storage.has(journal)) storage.set(journal,newer);
      return storage.get(key);
    });
    await tap("Resume review");
    assert.deepEqual({calls,writes:writes()},{calls:[],writes:0});
    assert.equal(storage.get(journal),newer);
    assert.equal(storage.get(legacy),raw);
    assert.match(text(),/latest review changed/);
  });
}

for (const changed of ["review","browser"])
test("revalidating a retained review never delivers another " + changed + "'s pending Clear", async t => {
  const calls = [], serve = jobServer();
  let revision = "v1";
  const {tap,window,storage,text} = await submitPreview(t,{},(path,options)=>{
    calls.push(path.split("/").pop());
    if (path.endsWith("/clear")) return Response.json({state:"cleared",command:JSON.parse(options.body).command});
    return serve(path,options);
  },undefined,()=>Response.json({kind:"miss",ply:0,revision,answers:[]}));
  await tap("White");
  await tap("New game");
  const address = JSON.parse(storage.get(journal));
  const newer = competingReview("pending",{...address,[changed]:crypto.randomUUID()});
  revision = "v2";
  const writes = observeWrites(t,window);
  t.mock.method(navigator.locks,"request",async (name,options,task)=>{
    const result = await task();
    storage.set(journal,newer);
    return result;
  },{times:1});
  await tap("Resume review");
  assert.deepEqual({calls,writes:writes()},{calls:["start","status"],writes:0});
  assert.equal(storage.get(journal),newer);
  assert.match(text(),/latest review changed/);
});

for (const phase of ["active refresh","same side","fresh predecessor"]) {
  test(phase + " cannot use the same review ID in another browser", async t => {
    const calls = [], serve = jobServer();
    const {tap,window,storage,text} = await submitPreview(t,{},(path,options)=>{
      calls.push(path.split("/").pop());
      if (path.endsWith("/clear")) return Response.json({state:"cleared",command:JSON.parse(options.body).command});
      return serve(path,options);
    });
    await tap("White");
    const {review} = JSON.parse(storage.get(journal));
    const newer = competingReview("pending",{browser:crypto.randomUUID(),review});
    const writes = observeWrites(t,window);
    if (phase !== "active refresh") await tap("Playing as white · Change side");
    if (phase === "fresh predecessor") {
      t.mock.method(navigator.locks,"request",async (name,options,task)=>{
        storage.set(journal,newer);
        return task();
      });
      await tap("Black");
    } else {
      storage.set(journal,newer);
      if (phase === "same side") await tap("White");
      else await act(async()=>window.dispatchEvent(new window.Event("storage")));
    }
    assert.deepEqual({calls,writes:writes()},{calls:["start"],writes:0});
    assert.equal(storage.get(journal),newer);
    assert.match(text(),/latest review changed/);
  });
}

for (const field of ["body.dataset","body.browser","body.review","prior.dataset","prior.browser","prior.review"]) {
  test("a changed pending " + field + " cannot authorize delivery or rollback", async t => {
    const calls = [];
    const {tap,window,storage} = await submitPreview(t,{},path=>{
      calls.push(path);
      return Response.json({code:"review_conflict"},{status:409});
    });
    const entry = JSON.parse(competingReview("pending"));
    storage.set(journal,JSON.stringify(entry.pending.prior));
    await tap("New game");
    const [part,key] = field.split(".");
    entry.pending[part][key] = crypto.randomUUID();
    const raw = JSON.stringify(entry), writes = observeWrites(t,window);
    storage.set(journal,raw);
    await tap("Resume review");
    assert.deepEqual({calls,writes:writes()},{calls:[],writes:0});
    assert.equal(storage.get(journal),raw);
  });
}

for (const status of [200,409]) test("a late Clear " + status + " preserves another browser's handle", async t => {
  const entry = JSON.parse(competingReview("pending"));
  const newer = competingReview("confirmed",{browser:crypto.randomUUID(),review:entry.review});
  const calls = [];
  const {tap,window,storage} = await submitPreview(t,{},(path,options)=>{
    calls.push(JSON.parse(options.body));
    storage.set(journal,newer);
    return status === 200 ? Response.json({state:"cleared",command:entry.pending.body.command})
      : Response.json({code:"review_conflict"},{status});
  });
  storage.set(journal,JSON.stringify(entry));
  await tap("New game");
  const writes = observeWrites(t,window);
  await tap("Clear review");
  assert.deepEqual(calls,[entry.pending.body]);
  assert.equal(writes(),0);
  assert.equal(storage.get(journal),newer);
});

for (const label of ["Resume review","Clear review","legacy Clear"]) {
  test(label + " respects a competing tombstone", async t => {
    const calls = [];
    const {tap,window,storage} = await submitPreview(t,{},jobServer(action=>{ calls.push(action); }));
    const old = label === "legacy Clear";
    if (old) storage.set(legacy,legacyCheckpoint(Date.now()+50000));
    else await tap("White");
    await tap("New game");
    const address = old ? undefined : JSON.parse(storage.get(journal));
    storage.set(journal,competingReview("cleared",address));
    const before = new Map(storage), writes = observeWrites(t,window);
    await tap(old ? "Clear review" : label);
    assert.deepEqual({calls,writes:writes()},{calls:old ? [] : ["start"],writes:0});
    assert.deepEqual(storage,before);
  });
}

test("a denied fresh predecessor read cannot authorize Start", async t => {
  const calls = [];
  const {tap,window,text} = await submitPreview(t,{},jobServer(action=>{ calls.push(action); }));
  const writes = observeWrites(t,window);
  t.mock.method(window.localStorage,"getItem",()=>{ throw new Error("unavailable"); },{times:1});
  await tap("White");
  assert.deepEqual({calls,writes:writes()},{calls:[],writes:0});
  assert.match(text(),/Allow browser storage/);
});

test("a compatible browser-only checkpoint migrates without leaking headers or extending expiry", async t => {
  let input;
  const {tap,storage} = await submitPreview(t,{},jobServer((action,body)=>{ if(action==="start") input=body; }));
  const expires = Date.now()+50000;
  storage.set(legacy,legacyCheckpoint(expires));
  await tap("New game");
  await tap("Resume review");
  assert.deepEqual(input.records,[{done:true},{confirm:true}]);
  assert.equal(input.migrated_expires,expires);
  assert.doesNotMatch(JSON.stringify(input),/secret|answers/);
  assert.equal(storage.has(legacy),false);
});

function onAdmissionRead(t,window,storage,inspect) {
  t.mock.method(navigator.locks,"request",async (name,options,task)=>{
    const read = t.mock.method(window.localStorage,"getItem",key=>{
      if (key === legacy && !storage.has(journal)) inspect();
      return storage.get(key);
    });
    try { return await task(); } finally { read.mock.restore(); }
  });
}

test("migration admits both saved stages from one locked checkpoint read", async t => {
  let reads = 0, clockReads = 0;
  const starts = [];
  const {tap,window,storage} = await submitPreview(t,{},jobServer((action,body)=>{ starts.push(body); }));
  const expires = Date.now()+50000;
  const raw = legacyCheckpoint(expires);
  storage.set(legacy,raw);
  await tap("New game");
  onAdmissionRead(t,window,storage,()=>{
    if (++reads === 2) throw new Error("second admission read denied");
    t.mock.method(Date,"now",()=>{
      if (!storage.has(journal)) clockReads++;
      return expires-1;
    });
  });
  await tap("Resume review");
  const {browser,review,command,records} = starts[0];
  assert.deepEqual(JSON.parse(storage.get(journal)),{browser,review,command});
  assert.equal(storage.has(legacy),false);
  assert.deepEqual({reads,requests:starts.length,records},{reads:1,requests:1,records:JSON.parse(raw).records});
  assert.equal(clockReads,1);
  assert.equal(starts[0].issued,expires-1);
});

for (const failure of ["denied read","changed bytes","expired","denied journal"]) {
  test("migration sends no Start on " + failure, async t => {
    const calls = [];
    const {tap,window,storage,text} = await submitPreview(t,{},jobServer(action=>{ calls.push(action); }));
    const expires = Date.now()+50000;
    const raw = legacyCheckpoint(expires);
    storage.set(legacy,raw);
    await tap("New game");
    const write = t.mock.method(window.localStorage,"setItem",(key,value)=>{
      if (failure === "denied journal") throw new Error("journal unavailable");
      storage.set(key,value);
    });
    onAdmissionRead(t,window,storage,()=>{
      if (failure === "denied read") throw new Error("legacy unavailable");
      if (failure === "changed bytes") storage.set(legacy,raw+" ");
      if (failure === "expired") t.mock.method(Date,"now",()=>expires);
    });
    await tap("Resume review");
    assert.deepEqual(calls,[]);
    assert.equal(write.mock.callCount(),Number(failure === "denied journal"));
    assert.equal(storage.has(journal),false);
    assert.equal(storage.get(legacy),failure === "changed bytes" ? raw+" " : raw);
    assert.match(text(),failure.startsWith("denied") ? /Allow browser storage/ : /latest review changed/);
  });
}

for (const method of ["getItem","removeItem"]) test("a migrated Start survives denied legacy " + method, async t => {
  const calls = [];
  const {tap,window,storage,text} = await submitPreview(t,{},jobServer(action=>{
    calls.push(action);
    if (action !== "start") return;
    const original = window.localStorage[method];
    t.mock.method(window.localStorage,method,key=>{
      if (key === legacy) throw new Error("cleanup denied");
      return original(key);
    });
  }));
  const raw = legacyCheckpoint(Date.now()+50000);
  storage.set(legacy,raw);
  await tap("New game");
  await tap("Resume review");
  assert.match(text(),/Analysis complete.*2 of 2 checked/);
  await tap("New game");
  await tap("Clear review");
  assert.equal(JSON.parse(storage.get(journal)).cleared,true);
  assert.equal(storage.get(legacy),raw);
  assert.doesNotMatch(text(),/Resume review/);
  assert.deepEqual(calls,["start","clear"]);
});

test("a migration settling after navigation leaves replacement bytes under one lock", async t => {
  let accept;
  const {tap,storage} = await submitPreview(t,{},jobServer((action,body,result)=>
    new Promise(resolve=>{ accept = () => resolve(Response.json(result)); })));
  const lock = t.mock.method(navigator.locks,"request");
  const raw = legacyCheckpoint(Date.now()+50000);
  storage.set(legacy,raw);
  await tap("New game");
  await tap("Resume review");
  const {browser,review,command} = JSON.parse(storage.get(journal)).pending.body;
  await tap("Back to Games");
  storage.set(legacy,raw+" ");
  await act(async()=>accept());
  assert.equal(lock.mock.callCount(),1);
  await lock.mock.calls[0].result;
  assert.deepEqual(JSON.parse(storage.get(journal)),{browser,review,command});
  assert.equal(storage.get(legacy),raw+" ");
});

test("a denied v2 confirmation preserves the migration for exact replay", async t => {
  const calls = [], starts = [];
  const {tap,window,storage,text} = await submitPreview(t,{},jobServer((action,body)=>{
    calls.push(action);
    if (action === "start") starts.push(body);
  }));
  const expires = Date.now()+50000;
  const raw = legacyCheckpoint(expires);
  storage.set(legacy,raw);
  await tap("New game");
  const write = window.localStorage.setItem;
  const denied = t.mock.method(window.localStorage,"setItem",(key,value)=>{
    if (key === journal && !JSON.parse(value).pending) throw new Error("receipt unavailable");
    write(key,value);
  });
  await tap("Resume review");
  assert.match(text(),/Allow browser storage/);
  assert.deepEqual(JSON.parse(storage.get(journal)).pending.body,starts[0]);
  assert.equal(storage.get(legacy),raw);
  denied.mock.restore();
  t.mock.method(Date,"now",()=>expires+1000);
  storage.set(legacy,raw+" ");
  await tap("Back to Games");
  await tap("Review a game");
  await tap("Resume review");
  assert.deepEqual(calls,["start","start","status"]);
  assert.deepEqual(starts[1],starts[0]);
  assert.equal(storage.get(legacy),raw+" ");
  assert.match(text(),/Analysis complete.*2 of 2 checked/);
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
