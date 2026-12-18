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
      if (!body) return Response.json(url.searchParams.has("game") ? game : {lines:[],games:[{id:"saved",name:"King pawn",result:game.result}]});
      const receipt = value => Response.json({...value,request:body.request,dataset:"profile"});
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
  } finally {
    model.resolve(); report.resolve(); lateMove.resolve(); lateFinish.resolve();
    await act(async()=>root.unmount());
    restoreGeometry();
    Object.assign(globalThis,previous);
  }
});
