import { selectionAttempt, commandAttempt } from "./src/api.js";
import assert from "node:assert/strict";
import { createRequire } from "node:module";
import { fileURLToPath } from "node:url";
import { test } from "node:test";
import { build } from "esbuild";
import { parseHTML } from "linkedom";
import { act, createElement } from "react";
import { assertOpponentArrow, installBoardGeometry, playBoardMove } from "./board-fixture.js";

test("mounted Spar confirms a Browse prefix, resumes a learner decision and finishes while Maia waits", t => exerciseSpar(t));
for (const hold of ["opponent fetch", "opponent decode", "evidence decode"]) {
  test("mounted Spar limits physical " + hold, t => exerciseSpar(t, hold));
}

async function exerciseSpar(t, hold) {
  const { outputFiles: [bundle] } = await build({
    stdin: { contents: 'export { Spar } from "./src/spar.jsx";',
      resolveDir: fileURLToPath(new URL(".", import.meta.url)) },
    bundle: true, platform: "node", format: "cjs", external: ["react", "react-dom"],
    loader: { ".svg": "dataurl" }, write: false,
  });
  const { document, window } = parseHTML("<html><body><main></main></body></html>");
  window.matchMedia = () => ({ matches: true });
  const restoreGeometry = installBoardGeometry(window);
  const storage = new Map();
  const model = Promise.withResolvers();
  const evidence = Promise.withResolvers();
  const report = Promise.withResolvers();
  const calls = [];
  let reviewGeneration=0;
  let busyAdmissions=0;
  let retainedCapped=false;
  let heldPending=false;
  let loseSecondStatus=true;
  let reportFails = true;
  let withheld = false;
  let heldReport;
  const channels = new Set();
  const lateMove = Promise.withResolvers();
  const lateFinish = Promise.withResolvers();
  let savedLine;
  let sourceBasis = "source";
  let protectedChoices = false;
  let remountCase = false;
  let heldMove = null;
  let heldFinish = null;
  let recoveryCase = false;
  let failLatest = false;
  let lostMove = null;
  let failOpponent = false;
  let timingRecoveryCase = false;
  let noteHidden = false, reportOnly = false;
  let automaticRetry = false;
  let unavailableAttempts = 0;
  const automaticRequests = [];
  const turnEvents = [];
  let heldAutomaticReply;
  const recoveredTiming = [];
  const learnerTiming = [];
  let game = { id:"saved", revision:0, line:{ id:"line", name:"King pawn", color:"white", moves:["d2d4"] },
    route:{ fen:"",moves:[] }, free:false, departure:null, result:null };
  const globals = {
    BroadcastChannel: class {
      constructor(name) { if (name === "tempo-opening-disclosure") channels.add(this); }
      postMessage(data) { for (const peer of channels) if (peer !== this) peer.onmessage?.({ data }); }
      close() { channels.delete(this); }
    },
    window, document, HTMLElement:window.HTMLElement, IS_REACT_ACT_ENVIRONMENT:true,
    requestAnimationFrame: callback => setTimeout(callback,0), cancelAnimationFrame:clearTimeout,
    getComputedStyle: window.getComputedStyle,
    ResizeObserver:class { observe() {} disconnect() {} },
    sessionStorage:{ getItem:key=>storage.get(key)??null, setItem:(key,value)=>storage.set(key,value), removeItem:key=>storage.delete(key) },
    fetch: async (path, options) => {
      const url = new URL(path,"http://tempo.test");
      const body = options.body && JSON.parse(options.body);
      calls.push({path:url.pathname,body});
      if (automaticRetry && url.pathname === "/api/spar") {
        if (!body && url.searchParams.has("game")) turnEvents.push([url.searchParams.has("departure") ? "departure" : "read", url.searchParams.get("game")]);
        if (body?.kind === "opponent") turnEvents.push(["opponent", body.revision]);
      }
      if (["/api/study/next", "/api/study/opening-line"].includes(url.pathname)) return Response.json({});
      if (url.pathname === "/api/context") return Response.json({dataset:"profile"});
      if (url.pathname === "/api/openings/browse") {
        if (body.book) {
          assert.equal(body.projection, "prefix");
          return Response.json({kind:"prefix", disclosure_basis:protectedChoices ? "blind" : "open", matched:body.moves.length, next:protectedChoices || body.moves.length ? [] : ["e2e4"], spar_basis:sourceBasis});
        }
        throw new Error("Spar must not use protected opening browsing for repertoire choices");
      }
      if (url.pathname === "/api/openings/repertoires") {
        assert.equal(url.searchParams.get("dataset"), "profile");
        assert.equal(url.searchParams.get("learner_color"), "white");
        return Response.json([{id:"fixture", color:"white", example_line:"public name sentinel",name_revision:1},
          {id:"other", color:"white", example_line:"Other repertoire",name_revision:1}]);
      }
      if (url.pathname === "/api/spar/report") {
        await report.promise;
        if (reportFails) { reportFails = false; throw new Error("Report unavailable"); }
        if (heldReport) {
          const pending = heldReport;
          heldReport = null;
          await pending.promise;
        } else if (withheld || reportOnly) return Response.json({code:"opening_answer_withheld"}, {status:409});
        return Response.json({game:"saved",revision:2,learner:{status:"no_departure"},opponent:{status:"unknown"},
          tactics:{status:"complete",missed:[]}});
      }
      if (url.pathname === "/api/spar/review") {
        if (body) {
          if (retainedCapped) throw Error("admission offline");
          if (heldPending) return Response.json({status:"pending",generation:1});
          if (body.ply!==undefined) return Response.json({status:"pending"});
          if (!reviewGeneration && busyAdmissions<4) {
            busyAdmissions++;
            return Response.json({status:"busy"});
          }
          if (!reviewGeneration) assert.equal(body.retry_generation,undefined);
          if (body.retry_generation!==undefined) assert.equal(body.retry_generation,reviewGeneration);
          if(reviewGeneration===2 && body.retry_generation===2)return Response.json({status:"complete",generation:2});
          if (!reviewGeneration || body.retry_generation!==undefined) reviewGeneration++;
          if(reviewGeneration===1) throw Error("admission response lost");
          return Response.json({status:"pending",generation:reviewGeneration});
        }
        if(retainedCapped && withheld) return Response.json({code:"opening_answer_withheld"}, {status:409});
        if(reviewGeneration===2 && loseSecondStatus){loseSecondStatus=false;throw Error("status delivery failed");}
        return Response.json({game:game.id,revision:game.revision,generation:reviewGeneration,status:heldPending && reviewGeneration?"pending":retainedCapped?"capped":!reviewGeneration?"not_started":reviewGeneration===1?"partial":"complete",
          processed:game.route.moves.length,total:retainedCapped?128:game.route.moves.length,game_plies:retainedCapped?129:game.route.moves.length,
          evaluation:{status:"complete",checked:0,eligible:0,failures:{}},
          short_mates:{status:"complete",checked:1,eligible:1},
          material_tactics:{status:reviewGeneration===1?"partial":"complete",checked:0,eligible:1,failures:{busy:1}},
          moments:retainedCapped ? [{ply:0,learner:true,played:"e2e4",
            mate:{missed:true,distance:1,routes:[["d2d4"]]}}] : []});
      }
      if (url.pathname === "/api/spar/evidence") {
        if (hold === "evidence decode") return { ok: true, json: () => evidence.promise };
        return Response.json({kind:"complete"});
      }
      assert.equal(url.pathname,"/api/spar");
      if (!body) {
        if (url.searchParams.has("departure")) {
          if (noteHidden) return Response.json({code:"opening_answer_withheld"},{status:409});
          return Response.json({game:game.id,revision:game.revision,departure:game.departure,
            expected:game.line.moves[game.departure]});
        }
        if (url.searchParams.has("game") && failLatest) throw new Error("Saved game unavailable");
        return Response.json(url.searchParams.has("game") ? game : {lines:savedLine ? [protectedChoices ? {...savedLine,moves:[],withheld:true} : savedLine] : [],games:[{id:game.id,name:"King pawn",result:game.result}]});
      }
      const receipt = value => Response.json({...value,request:body.request,dataset:"profile"});
      if (body.kind === "save_line") {
        if (body.route_basis !== undefined && body.route_basis !== sourceBasis) return Response.json({kind:"rejected",error:"Saved route changed"});
        savedLine = {...body.line, revision:1};
        return receipt({id:savedLine.id});
      }
      if (timingRecoveryCase && body.kind === "move") {
        if (body.revision === 0) {
          assert.equal(body.request,"lost-timing-receipt");
          return receipt({...game,revision:1,route:{fen:"",moves:["e2e4"]}});
        }
        recoveredTiming.push(body.timing.status);
        if (body.revision === 2) {
          assert.equal(body.movement,"g1f3");
          game={...game,revision:4,route:{fen:"",moves:["e2e4","e7e5","g1f3","b8c6"]}};
          return Response.json({kind:"rejected",error:"Stale revision"});
        }
        if (body.revision === 4) {
          assert.equal(body.movement,"f1b5");
          game={...game,revision:5,route:{fen:"",moves:["e2e4","e7e5","g1f3","b8c6","f1b5"]}};
          return receipt(game);
        }
        assert.equal(body.revision,6);
        assert.equal(body.movement,"b5a4");
        game={...game,revision:7,route:{fen:"",moves:["e2e4","e7e5","g1f3","b8c6","f1b5","a7a6","b5a4"]},result:"Ended early (unfinished)"};
        return receipt(game);
      }
      if (automaticRetry && body.kind === "opponent") {
        assert.equal(body.revision,1);
        automaticRequests.push(body.request);
        if (unavailableAttempts-- > 0) return Response.json({kind:"opponent_unavailable"});
        game={...game,revision:2,route:{fen:"",moves:["e2e4","e7e5"]}};
        if (heldAutomaticReply) await heldAutomaticReply.promise;
        return receipt(game);
      }
      if (timingRecoveryCase && body.kind === "opponent") {
        assert.equal(body.revision,5);
        game={...game,revision:6,route:{fen:"",moves:["e2e4","e7e5","g1f3","b8c6","f1b5","a7a6"]}};
        throw new Error("Accepted Maia response lost");
      }
      if (recoveryCase && body.kind === "move") {
        learnerTiming.push(body.timing.status);
        if (body.revision === 0) {
          if (lostMove) { assert.equal(body.request,lostMove); return receipt(game); }
          lostMove=body.request;
          game={...game,revision:1,route:{fen:"",moves:["e2e4"]}};
          throw new Error("Lost accepted response");
        }
        assert.equal(body.revision,2);
        failLatest=true;
        return Response.json({kind:"rejected",error:"Stale revision"});
      }
      if (recoveryCase && body.kind === "opponent") {
        assert.equal(body.revision,1);
        if (failOpponent) { failLatest=true; throw new Error("Maia response lost"); }
        game={...game,revision:2,route:{fen:"",moves:["e2e4","e7e5"]}};
        return receipt(game);
      }
      if (body.kind === "move") {
        assert.equal(body.revision,0);
        assert.equal(body.movement,"e2e4");
        assert.equal(body.timing.status,"interrupted");
        const accepted = {...game,revision:1,route:{fen:"",moves:["e2e4"]},free:true,departure:0};
        if (remountCase && heldMove) {
          assert.equal(body.request,heldMove);
          return receipt(accepted);
        }
        game=accepted;
        if (remountCase) { heldMove=body.request; await lateMove.promise; }
        return receipt(accepted);
      }
      if (body.kind === "opponent") {
        assert.equal(body.revision,1);
        if (hold === "opponent decode") return { ok: true, json: () => model.promise };
        await model.promise;
        return Response.json({kind:"rejected",error:"Stale opponent turn"});
      }
      assert.equal(body.kind,"finish");
      assert.equal(body.revision,1);
      game = {...game,revision:2,result:"Ended early (unfinished)"};
      if (remountCase) { heldFinish=body.request; await lateFinish.promise; }
      return receipt(game);
    },
  };
  const previous = Object.fromEntries(Object.keys(globals).map(key=>[key,globalThis[key]]));
  Object.assign(globalThis,globals);
  const mod = { exports:{} };
  new Function("module","exports","require",bundle.text)(mod,mod.exports,createRequire(import.meta.url));
  document.oninput = null;
  const { createRoot } = await import("react-dom/client");
  const root = createRoot(document.querySelector("main"));
  const button = text => [...document.querySelectorAll("button")].find(node=>node.textContent.trim()===text);
  const click = async text => act(async ()=>{
    const node = button(text);
    assert.ok(node && !node.disabled,text);
    node.dispatchEvent(new window.Event("click",{bubbles:true}));
  });
  try {
    const initialRoute = {dataset:"profile", repertoire:"fixture", color:"white", moves:["e2e4"]};
    await act(async()=>root.render(createElement(mod.exports.Spar, {initialRoute})));
    assert.ok(button("Save as Spar line").disabled);
    const name = document.querySelector("input");
    // Linkedom omits the browser default type for a bare input.
    name.type = "text";
    await act(async()=>{
      Object.getOwnPropertyDescriptor(window.HTMLInputElement.prototype,"value").set.call(name,"King pawn prefix");
      name.dispatchEvent(new window.Event("input",{bubbles:true}));
    });
    sourceBasis = "revised-source";
    await click("Save as Spar line");
    assert.equal(name.value,"King pawn prefix");
    assert.ok(document.body.textContent.includes("Saved route changed"));
    await click("Save as Spar line");
    const saves = calls.filter(call=>call.body?.kind==="save_line").map(call=>call.body);
    assert.deepEqual(saves.map(command=>command.route_basis),["source","revised-source"]);
    assert.deepEqual(saves[0].line,saves[1].line);
    assert.deepEqual(savedLine,{id:saves[0].line.id, color:"white", repertoire:"fixture",
      name:"King pawn prefix", moves:["e2e4"], revision:1});
    assert.ok(document.querySelector('option[value="'+savedLine.id+'"]').selected);
    assert.equal(button("Start game").disabled,false);
    assert.equal(storage.size,0);
    await act(async()=>root.render(createElement(mod.exports.Spar, {initialRoute:{...initialRoute,name:savedLine.name}})));
    assert.equal(button("Save as Spar line"), undefined);
    await click("Use existing Spar line");
    assert.equal(calls.filter(call=>call.body?.kind==="save_line").length,2);
    assert.equal(button("Start game").disabled,false);
    await click("Edit line");
    const lineText = () => Array.from(document.querySelectorAll("input")).find(input=>input.value==="e2e4");
    assert.ok(lineText());
    protectedChoices=true;
    await act(async()=>{await selectionAttempt("study/next",{});});
    assert.ok(!lineText(), "protected named moves must disappear from an open editor");
    protectedChoices=false;
    await act(async()=>{await commandAttempt("study/opening-line",{});});
    assert.ok(lineText(), "same-revision Spar edit resumes after settlement");
    await click("Cancel");
    await click("Choose repertoire line");
    assert.ok(document.body.textContent.includes("public name sentinel"));
    const choices = document.querySelector('option[value="fixture"]').parentNode;
    Object.defineProperty(choices, "value", {value:"fixture", configurable:true});
    await act(async()=>choices.dispatchEvent(new window.Event("change",{bubbles:true})));
    assert.ok(button("e4"));
    protectedChoices = true;
    await act(async () => { await selectionAttempt("study/next", {}); });
    assert.equal(Boolean(button("e4")), false, "visible route picker revokes saved replies");
    assert.ok(document.body.textContent.includes("public name sentinel"));
    protectedChoices = false;
    await act(async () => { await commandAttempt("study/opening-line", {}); });
    await click("e4");
    assert.ok(calls.some(call=>call.body?.projection==="prefix" && call.body.book.id==="fixture" && call.body.moves.join(" ")==="e2e4"));
    assert.ok(document.body.textContent.includes("e4"));
    await click("Cancel");
    await click("Choose repertoire line");
    Object.defineProperty(document, "hidden", {value:true, configurable:true});
    await act(async()=>document.dispatchEvent(new window.Event("visibilitychange")));
    protectedChoices = true;
    Object.defineProperty(document, "hidden", {value:false, configurable:true});
    await act(async()=>document.dispatchEvent(new window.Event("visibilitychange")));
    assert.ok(document.body.textContent.includes("public name sentinel"));
    assert.ok(document.body.textContent.includes("Other repertoire"));
    assert.ok(document.querySelector('option[value="fixture"]'), "Current choices must survive disclosure changes between drafts");
    await click("Cancel");
    await click("Create custom line");
    assert.equal(protectedChoices, true);
    const manualChoices = document.querySelector('option[value="fixture"]').parentNode;
    Object.defineProperty(manualChoices, "value", {value:"fixture", configurable:true});
    await act(async()=>manualChoices.dispatchEvent(new window.Event("change",{bubbles:true})));
    const [manualName, manualMoves] = document.querySelectorAll("input");
    const enter = async (input, value) => act(async()=>{
      input.type = "text";
      Object.getOwnPropertyDescriptor(window.HTMLInputElement.prototype,"value").set.call(input,value);
      input.dispatchEvent(new window.Event("input",{bubbles:true}));
    });
    await enter(manualName, "Ruy Lopez");
    await enter(manualMoves, "e2e4 e7e5 g1f3 b8c6 f1b5");
    await click("Save line");
    const manualSave = calls.filter(call=>call.body?.kind==="save_line").at(-1).body;
    assert.equal(manualSave.route_basis, undefined);
    assert.equal(manualSave.line.repertoire, "fixture");
    assert.equal(manualSave.line.name, "Ruy Lopez");
    assert.deepEqual(manualSave.line.moves,["e2e4","e7e5","g1f3","b8c6","f1b5"]);
    assert.equal(button("Start game").disabled,false);
    assert.ok(!calls.some(call=>call.body?.choice_color), "Spar choices must never depend on Study disclosure");
    await click("King pawn · Resume");
    const board = document.querySelector('[aria-label="Interactive chessboard"]');
    assert.ok(board);
    await act(async()=>playBoardMove(window,board,"e2e4"));
    for (let attempt=0; attempt<20 && !calls.some(call=>call.body?.kind==="opponent"); attempt++) await act(async()=>new Promise(resolve=>setTimeout(resolve,25)));
    assert.ok(calls.some(call=>call.body?.kind==="opponent"),JSON.stringify(calls)+" "+document.body.textContent);
    if (hold === "evidence decode") {
      const offers = () => calls.filter(c => c.path === "/api/spar/evidence");
      assert.equal(offers().length, 1);
      const another = async id => {
        game = { ...game, id, revision:0, route:{fen:"",moves:[]}, free:false, departure:null, result:null };
        await act(async () => root.render(createElement(mod.exports.Spar, {key:id})));
        await click("King pawn · Resume");
        await act(async () => playBoardMove(window, document.querySelector('[aria-label="Interactive chessboard"]'), "e2e4"));
        for (let i = 0; i < 20 && !game.revision; i++) await act(async () => new Promise(r => setTimeout(r, 25)));
        assert.equal(game.revision, 1, "fresh learner command proceeds independently");
      };
      await another("second");
      assert.equal(offers().length, 1, "remount must drop optional evidence while decoding");
      await act(async () => evidence.resolve({kind:"complete"}));
      await another("third");
      assert.deepEqual(offers().map(x => x.body.game), ["saved", "third"]);
      return;
    }
    if (hold) {
      const opponents = () => calls.filter(c => c.body?.kind === "opponent").map(c => c.body);
      const original = opponents()[0];
      t.mock.timers.enable({apis:["setTimeout"]});
      const tick = ms => act(async () => t.mock.timers.tick(ms));
      for (let i = 0; i < 3; i++) {
        for (const hidden of [true, false]) {
          Object.defineProperty(document, "hidden", {value:hidden, configurable:true});
          await act(async () => document.dispatchEvent(new window.Event("visibilitychange")));
        }
        await tick(10000);
      }
      assert.equal(opponents().length, 1, "hidden opponent delivery has not physically settled");
      await act(async () => model.resolve({kind:"opponent_unavailable"}));
      await tick(10000);
      assert.deepEqual(opponents().slice(0, 2), [original, original], "retry preserves request and game revision");
      await click("End early for review");
      assert.ok(document.body.textContent.includes("Ended early (unfinished)"));
      t.mock.timers.reset();
      return;
    }
    assert.ok(!document.body.textContent.includes("Mate-in-one check"));
    assert.ok(!document.body.textContent.includes("Key moments"));
    await click("End early for review");
    assert.ok(document.body.textContent.includes("Ended early (unfinished)"));
    assert.ok(document.body.textContent.includes("Preparing report"));
    const note = "Played e4, expected d4 · Review ply 1";
    assert.ok(button(note), "saved departure explains both moves during optional report preparation");
    await act(async()=>{ model.resolve(); report.resolve(); });
    assert.ok(document.body.textContent.includes("Report unavailable"));
    const readsBeforeDeparture = calls.length;
    await click(note);
    assert.equal(document.querySelector('[aria-label="Interactive chessboard"]').dataset.fen.split(" ")[1], "w");
    assert.equal(button("Close analysis"), undefined);
    assert.equal(calls.length, readsBeforeDeparture, "departure review uses saved game values");
    await click("Retry report");
    assert.ok(document.body.textContent.includes("Mate-in-one check"));
    assert.match(document.body.textContent, /Learner repertoire · No identified departure/);
    assert.equal(busyAdmissions, 0, "the command owner offers automatic review");
    await click("Start analysis");
    const changeStudy = async blind => {
      withheld = blind;
      await act(async () => { for (const channel of channels) channel.onmessage?.(); });
    };
    noteHidden=true;
    await changeStudy(false);
    assert.equal(Boolean(button(note)), false, "the named line needs its own current authorization");
    assert.match(document.body.textContent, /No identified departure/);
    noteHidden=false;
    const stale = heldReport = Promise.withResolvers();
    await changeStudy(false);
    assert.equal(heldReport, null, "invalidation reauthorizes the visible game");
    await changeStudy(true);
    await act(async () => stale.resolve());
    assert.doesNotMatch(document.body.textContent, /No identified departure/);
    assert.match(document.body.textContent, /Finish the active Study exercise/);
    assert.ok(button(note), "game replay remains available");
    assert.match(document.body.textContent, /Key moments/, "independent engine report remains available");
    await changeStudy(false);
    assert.match(document.body.textContent, /Learner repertoire · No identified departure/);
    assert.ok(document.body.textContent.includes("No eligible moves"));
    for(let i=0;i<60 && busyAdmissions<4;i++)await act(async()=>new Promise(resolve=>setTimeout(resolve,100)));
    assert.equal(busyAdmissions,4);
    await click("Retry analysis");
    assert.equal(reviewGeneration,1);
    assert.ok(document.body.textContent.includes("No eligible moves"));
    await click("Retry analysis");
    assert.equal(reviewGeneration,2);
    await click("Retry analysis");
    assert.equal(calls.filter(call=>call.body?.retry_generation===2).length,1);
    assert.ok(document.body.textContent.includes("No qualifying moments"));
    assert.equal(calls.filter(call=>call.body?.kind==="move").length,1);
    assert.equal(storage.size,0);
    const savedGeneration=reviewGeneration;
    reviewGeneration=0;
    const priorPosts=calls.filter(call=>call.path==="/api/spar/review" && call.body).length;
    await act(async()=>root.render(createElement(mod.exports.Spar,{key:"interrupted-report"})));
    await click("King pawn · "+game.result);
    await changeStudy(false);
    const coldPosts=calls.filter(call=>call.path==="/api/spar/review" && call.body).length-priorPosts;
    if (button("Start analysis")) await click("Start analysis");
    const startedPosts=calls.filter(call=>call.path==="/api/spar/review" && call.body).length-priorPosts;
    // A pending status after peer invalidation cannot offer another job.
    reviewGeneration=0;
    heldPending=true;
    await act(async()=>root.render(createElement(mod.exports.Spar,{key:"pending-report"})));
    await click("King pawn · "+game.result);
    const pendingPosts=calls.filter(call=>call.path==="/api/spar/review" && call.body).length;
    reviewGeneration=1;
    await click("Start analysis");
    await changeStudy(false);
    assert.equal(calls.filter(call=>call.path==="/api/spar/review" && call.body).length,pendingPosts+1,
      "a pending review cannot be reissued on disclosure refresh");
    heldPending=false;
    reviewGeneration=savedGeneration;
    retainedCapped=true;
    const beforeCold=calls.filter(call=>call.path==="/api/spar/review" && call.body).length;
    await act(async()=>root.render(createElement(mod.exports.Spar,{key:"cold-report"})));
    await click("King pawn · "+game.result);
    assert.ok(document.body.textContent.includes("first 128 of 129 plies reviewed"));
    assert.equal(button("Retry analysis"),undefined);
    assert.equal(calls.filter(call=>call.path==="/api/spar/review" && call.body).length,beforeCold);
    assert.match(document.body.textContent, /Qualified alternatives d4/);
    await click("Review continuation");
    assert.ok(button("Return to game replay"));
    reportOnly=true;
    await act(async()=>new Promise(resolve=>setTimeout(resolve,3300)));
    assert.match(document.body.textContent,/Finish the active Study exercise/);
    assert.match(document.body.textContent,/Qualified alternatives d4/);
    assert.ok(button("Return to game replay"), "an authorized engine continuation survives repertoire refusal");
    reportOnly=false;
    noteHidden=true;
    await changeStudy(true);
    assert.equal(Boolean(button(note)), false, "the expected named move stays hidden");
    noteHidden=false;
    await changeStudy(false);
    assert.ok(button(note));
    await changeStudy(true);
    assert.doesNotMatch(document.body.textContent, /Qualified alternatives|Missed mate/);
    assert.equal(button("Return to game replay"), undefined);
    assert.ok(button(note));
    await changeStudy(false);
    assert.match(document.body.textContent, /Qualified alternatives d4/);
    assert.equal(calls.filter(call=>call.path==="/api/spar/review" && call.body).length,beforeCold);
    retainedCapped=false;
    // A detached command may settle after another mount has already recovered
    // it and journaled a different command. That old receipt must not clear it.
    remountCase=true;
    game={...game,revision:0,route:{fen:"",moves:[]},free:false,departure:null,result:null};
    await act(async()=>root.render(createElement(mod.exports.Spar,{key:"first-remount"})));
    await click("King pawn · Resume");
    await act(async()=>playBoardMove(window,document.querySelector('[aria-label="Interactive chessboard"]'),"e2e4"));
    for(let n=0;n<20&&!heldMove;n++) await act(async()=>new Promise(resolve=>setTimeout(resolve,25)));
    assert.ok(heldMove);
    await act(async()=>root.render(createElement(mod.exports.Spar,{key:"second-remount"})));
    await click("Retry saved request");
    await click("End early for review");
    assert.ok(heldFinish);
    assert.equal(JSON.parse(storage.get("tempo-spar-command:profile")).request,heldFinish);
    await act(async()=>lateMove.resolve());
    assert.equal(JSON.parse(storage.get("tempo-spar-command:profile")).request,heldFinish);
    await act(async()=>lateFinish.resolve());
    assert.equal(storage.size,0);
    // An accepted retry settles the journal even when its addressed reload
    // fails, but the obsolete board must not admit another command.
    recoveryCase=true;
    game={...game,revision:0,route:{fen:"",moves:[]},free:false,departure:null,result:null};
    await act(async()=>root.render(createElement(mod.exports.Spar,{key:"recovery"})));
    await click("King pawn · Resume");
    await act(async()=>playBoardMove(window,document.querySelector('[aria-label="Interactive chessboard"]'),"e2e4"));
    for(let n=0;n<20&&!button("Retry saved request");n++) await act(async()=>new Promise(resolve=>setTimeout(resolve,25)));
    failLatest=true;
    await click("Retry saved request");
    assert.equal(storage.size,0);
    assert.ok(document.body.textContent.includes("Command accepted"));
    assert.ok(!document.querySelector('[aria-label="Interactive chessboard"]'), "Stale board must be closed until addressed recovery");
    assert.equal(button("End early for review"),undefined);
    failLatest=false;
    await click("Refresh saved game");
    for(let n=0;n<20&&!document.body.textContent.includes("Your move");n++) await act(async()=>new Promise(resolve=>setTimeout(resolve,25)));
    assert.ok(document.body.textContent.includes("Your move"));
    await act(async()=>playBoardMove(window,document.querySelector('[aria-label="Interactive chessboard"]'),"g1f3"));
    for(let n=0;n<20&&!button("Refresh saved game");n++) await act(async()=>new Promise(resolve=>setTimeout(resolve,25)));
    assert.equal(learnerTiming.at(-1),"active", "Fresh learner turn after opponent-wait resume must not be marked interrupted");
    assert.ok(document.body.textContent.includes("Command rejected"));
    assert.ok(!document.querySelector('[aria-label="Interactive chessboard"]'), "Stale board must be closed until addressed recovery");
    assert.equal(storage.size,0);
    // Unknown opponent delivery also requires an authoritative reload before
    // another model choice or learner command can be sent.
    game={...game,revision:1,route:{fen:"",moves:["e2e4"]}};
    failOpponent=true;
    failLatest=false;
    await click("Refresh saved game");
    for(let n=0;n<20&&!document.body.textContent.includes("Maia outcome unknown");n++) await act(async()=>new Promise(resolve=>setTimeout(resolve,25)));
    assert.ok(document.body.textContent.includes("Maia outcome unknown"));
    assert.ok(!document.querySelector('[aria-label="Interactive chessboard"]'), "Stale board must be closed until addressed recovery");
    assert.equal(button("Retry Maia"),undefined);
    // Reload with a stale accepted receipt, while another tab has already
    // advanced to an existing learner turn. None of the elapsed interval
    // can be credited as known active thinking. The same applies after a
    // definitive stale-command rejection or a lost accepted Maia response.
    timingRecoveryCase=true;
    recoveryCase=false;
    failLatest=false;
    game={...game,revision:2,route:{fen:"",moves:["e2e4","e7e5"]},result:null};
    storage.set("tempo-spar-command:profile",JSON.stringify({kind:"move",dataset:"profile",request:"lost-timing-receipt",game:"saved",revision:0,movement:"e2e4",timing:{status:"active",ms:10}}));
    const evidenceBefore=calls.filter(call=>call.path==="/api/spar/evidence").length;
    assert.ok(evidenceBefore > 0, "a fresh move still offers evidence");
    await act(async()=>root.render(createElement(mod.exports.Spar,{key:"timing-recovery"})));
    await click("Retry saved request");
    const retryEvidence=calls.filter(call=>call.path==="/api/spar/evidence").length-evidenceBefore;
    assert.deepEqual({coldPosts,startedPosts,retryEvidence},{coldPosts:0,startedPosts:1,retryEvidence:0});
    assert.ok(document.body.textContent.includes("Your move"));
    await act(async()=>playBoardMove(window,document.querySelector('[aria-label="Interactive chessboard"]'),"g1f3"));
    for(let n=0;n<20&&!document.body.textContent.includes("Stale revision");n++) await act(async()=>new Promise(resolve=>setTimeout(resolve,25)));
    assert.equal(recoveredTiming[0],"interrupted","Learner turn recovered after an exact receipt retry must be interrupted");
    assert.ok(document.body.textContent.includes("Stale revision"));
    await act(async()=>playBoardMove(window,document.querySelector('[aria-label="Interactive chessboard"]'),"f1b5"));
    for(let n=0;n<20&&!document.body.textContent.includes("Accepted Maia response lost");n++) await act(async()=>new Promise(resolve=>setTimeout(resolve,25)));
    assert.equal(recoveredTiming[1],"interrupted","Learner turn recovered after a rejected command must be interrupted");
    assert.ok(document.body.textContent.includes("Your move"));
    await act(async()=>playBoardMove(window,document.querySelector('[aria-label="Interactive chessboard"]'),"b5a4"));
    for(let n=0;n<20&&recoveredTiming.length<3;n++) await act(async()=>new Promise(resolve=>setTimeout(resolve,25)));
    assert.equal(recoveredTiming[2],"interrupted","Learner turn recovered after a lost Maia response must be interrupted");
    timingRecoveryCase=false;
    automaticRetry=true;
    t.mock.timers.enable({apis:["setTimeout","Date"]});
    const advance = ms => act(async()=>t.mock.timers.tick(ms));
    Object.defineProperty(document,"hidden",{value:false,writable:true,configurable:true});
    const visibility = async hidden => act(async()=>{
      document.hidden=hidden;
      document.dispatchEvent(new window.Event("visibilitychange"));
    });
    const resumeAtOpponentTurn = async key => {
      game={...game,revision:1,route:{fen:"",moves:["e2e4"]},result:null};
      await act(async()=>root.render(createElement(mod.exports.Spar,{key})));
      await click("King pawn · Resume");
    };

    unavailableAttempts=6;
    await resumeAtOpponentTurn("automatic-retry");
    assert.equal(automaticRequests.length,1);
    for (const [index, delay] of [1000,2000,4000,8000,10000,10000].entries()) {
      await advance(delay-1);
      assert.equal(automaticRequests.length,index+1,"No inference before the scheduled retry");
      await advance(1);
      assert.equal(automaticRequests.length,index+2,"Temporary unavailability must retry without a click");
    }
    assert.ok(document.body.textContent.includes("Your move"));
    await advance(1);
    assertOpponentArrow(document.querySelector(".board-display"), "e7e5");
    assert.equal(new Set(automaticRequests).size,1,"Retries use the same addressed command");
    await advance(10000);
    assert.equal(automaticRequests.length,7,"Learner turn stops retries");

    unavailableAttempts=1;
    await resumeAtOpponentTurn("visible-retry");
    assert.equal(automaticRequests.length,8);
    assertOpponentArrow(document.querySelector(".board-display"));
    assert.ok(document.body.textContent.includes("Retrying automatically"));
    assert.equal(button("Retry Maia"),undefined);
    await visibility(true);
    await advance(10000);
    assert.equal(automaticRequests.length,8,"Hidden Spar must not retry");
    const beforeReturn = turnEvents.length;
    await visibility(false);
    const unchanged = turnEvents.slice(beforeReturn);
    assert.equal(automaticRequests.length,9,"Visibility return resumes Maia");
    assert.ok(document.body.textContent.includes("Your move"));

    unavailableAttempts=10;
    await resumeAtOpponentTurn("leave-retry");
    assert.equal(automaticRequests.length,10);
    await click("Saved games");
    await advance(10000);
    assert.equal(automaticRequests.length,10,"Leaving Spar game cancels retry delay");
    await click("King pawn · Resume");
    assert.equal(automaticRequests.length,11);
    await click("End early for review");
    await advance(10000);
    assert.equal(automaticRequests.length,11,"Finishing game cancels retry delay");

    unavailableAttempts=0;
    heldAutomaticReply=Promise.withResolvers();
    await resumeAtOpponentTurn("hidden-accepted");
    assert.equal(automaticRequests.length,12);
    await visibility(true);
    await visibility(false);
    assert.ok(document.body.textContent.includes("Your move"),"Read the accepted move after an interrupted model delivery");
    assert.equal(automaticRequests.length,12,"Accepted interrupted delivery must not cause another inference");
    await act(async()=>heldAutomaticReply.resolve());
    assert.ok(document.body.textContent.includes("Your move"));

    // Neither the backoff nor a completed inference grants the next turn.
    // Capture all return paths so a missing GET and an early POST are both visible.
    const observations = { unchanged };
    heldAutomaticReply=undefined;
    for (const change of ["advanced", "finished", "brief", "failed"]) {
      unavailableAttempts=1;
      await resumeAtOpponentTurn("paused-"+change);
      const command = automaticRequests.at(-1);
      await visibility(true);
      if (change === "advanced") game={...game, revision:2, route:{fen:"",moves:["e2e4","e7e5"]}};
      if (change === "finished") game={...game, revision:2, result:"Ended early (unfinished)"};
      await advance(change === "brief" ? 1 : 10000);
      failLatest=change === "failed";
      const start = turnEvents.length;
      await visibility(false);
      if (change === "brief") await advance(998);
      observations[change] = turnEvents.slice(start);
      await advance(1);
      if (change === "brief") {
        observations.atDeadline = turnEvents.slice(start);
        assert.equal(automaticRequests.at(-1),command);
      }
      if (change === "failed") assert.ok(document.body.textContent.includes("Maia outcome unknown"));
      if (change === "brief") assert.ok(document.body.textContent.includes("Your move"));
      if (change === "advanced") assert.ok(document.body.textContent.includes("Your move"));
    }
    const read = ["read", game.id];
    const opponent = ["opponent", 1];
    assert.deepEqual(observations, {
      unchanged: [read, opponent], advanced: [read], finished: [read, ["departure", game.id]], brief: [read], atDeadline: [read, opponent], failed: [read],
    }, "return must reload the addressed game first and retain the remaining retry delay");
    t.mock.timers.reset();
  } finally {
    evidence.resolve(); model.resolve(); report.resolve(); lateMove.resolve(); lateFinish.resolve(); heldAutomaticReply?.resolve();
    await act(async()=>root.unmount());
    restoreGeometry();
    Object.assign(globalThis,previous);
  }
}
