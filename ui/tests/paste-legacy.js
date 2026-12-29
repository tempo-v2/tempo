import assert from "node:assert/strict";
import { test } from "node:test";
import { Chess } from "chess.js";
import { loadReview, restoreRecords } from "../src/paste_checkpoint.js";
import { scanPlan, scanRules } from "../src/paste_review.js";
import { jobServer, submitPreview } from "./paste-fixture.js";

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
