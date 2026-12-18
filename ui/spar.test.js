import assert from "node:assert/strict";
import { createRequire } from "node:module";
import { fileURLToPath } from "node:url";
import { test } from "node:test";
import { build } from "esbuild";
import { parseHTML } from "linkedom";
import { act, createElement } from "react";
import { createRoot } from "react-dom/client";
import { installBoardGeometry, playBoardMove } from "./board-fixture.js";

test("mounted Spar resumes a learner decision and finishes while Maia waits", async t => {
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
  const report = Promise.withResolvers();
  const calls = [];
  const lateMove = Promise.withResolvers();
  const lateFinish = Promise.withResolvers();
  let remountCase = false;
  let heldMove = null;
  let heldFinish = null;
  let recoveryCase = false;
  let failLatest = false;
  let lostMove = null;
  let failOpponent = false;
  const learnerTiming = [];
  let game = { id:"saved", revision:0, line:{ id:"line", name:"King pawn", color:"white" },
    route:{ fen:"",moves:[] }, free:false, departure:null, result:null };
  const globals = {
    window, document, HTMLElement:window.HTMLElement, IS_REACT_ACT_ENVIRONMENT:true,
    requestAnimationFrame: callback => setTimeout(callback,0), cancelAnimationFrame:clearTimeout,
    getComputedStyle: window.getComputedStyle,
    ResizeObserver:class { observe() {} disconnect() {} },
    sessionStorage:{ getItem:key=>storage.get(key)??null, setItem:(key,value)=>storage.set(key,value), removeItem:key=>storage.delete(key) },
    fetch: async (path, options) => {
      const url = new URL(path,"http://tempo.test");
      const body = options.body && JSON.parse(options.body);
      calls.push({path:url.pathname,body});
      if (url.pathname === "/api/context") return Response.json({dataset:"profile"});
      if (url.pathname === "/api/spar/report") {
        await report.promise;
        return Response.json({game:"saved",revision:2,learner:{status:"unknown"},opponent:{status:"unknown"},
          tactics:{status:"complete",missed:[]}});
      }
      if (url.pathname === "/api/spar/evidence") return Response.json({kind:"complete"});
      assert.equal(url.pathname,"/api/spar");
      if (!body) {
        if (url.searchParams.has("game") && failLatest) throw new Error("Saved game unavailable");
        return Response.json(url.searchParams.has("game") ? game : {lines:[],games:[{id:"saved",name:"King pawn",result:game.result}]});
      }
      const receipt = value => Response.json({...value,request:body.request,dataset:"profile"});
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
  const root = createRoot(document.querySelector("main"));
  const button = text => [...document.querySelectorAll("button")].find(node=>node.textContent.trim()===text);
  const click = async text => act(async ()=>{
    const node = button(text);
    assert.ok(node && !node.disabled,text);
    node.dispatchEvent(new window.Event("click",{bubbles:true}));
  });
  try {
    await act(async()=>root.render(createElement(mod.exports.Spar)));
    await click("King pawn · Resume");
    const board = document.querySelector('[aria-label="Interactive chessboard"]');
    assert.ok(board);
    await act(async()=>playBoardMove(window,board,"e2e4"));
    for (let attempt=0; attempt<20 && !calls.some(call=>call.body?.kind==="opponent"); attempt++) await act(async()=>new Promise(resolve=>setTimeout(resolve,25)));
    assert.ok(calls.some(call=>call.body?.kind==="opponent"),JSON.stringify(calls)+" "+document.body.textContent);
    assert.ok(!document.body.textContent.includes("Mate-in-one check"));
    await click("End early for review");
    assert.ok(document.body.textContent.includes("Ended early (unfinished)"));
    assert.ok(document.body.textContent.includes("Preparing report"));
    await click("Previous");
    await act(async()=>{ model.resolve(); report.resolve(); });
    assert.ok(document.body.textContent.includes("Mate-in-one check"));
    assert.equal(calls.filter(call=>call.body?.kind==="move").length,1);
    assert.equal(storage.size,0);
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
  } finally {
    model.resolve(); report.resolve(); lateMove.resolve(); lateFinish.resolve();
    await act(async()=>root.unmount());
    restoreGeometry();
    Object.assign(globalThis,previous);
  }
});
