// Invoked only by the disposable Rust HTTP fixture. Mount the production Study
// controller and deliver its actual commands to that local fixture's database.
import assert from "node:assert/strict";
import { createRequire } from "node:module";
import { fileURLToPath } from "node:url";
import { build } from "esbuild";
import { parseHTML } from "linkedom";
import { act, createElement } from "react";
import { createRoot } from "react-dom/client";
import { installBoardGeometry, playBoardMove } from "./board-fixture.js";

const origin = new URL(process.env.TEMPO_SPAR_TEST_ORIGIN);
assert.equal(origin.hostname,"127.0.0.1");
assert.ok(origin.port);
const uiDir = fileURLToPath(new URL(".",import.meta.url));
const { outputFiles:[bundle] } = await build({
  stdin:{contents:'export { Study } from "./src/study.jsx"; export { Notifications } from "./src/notifications.jsx";',resolveDir:uiDir},
  bundle:true,platform:"node",format:"cjs",external:["react","react-dom"],loader:{".svg":"dataurl"},write:false,
  plugins:[{name:"Disposable journal storage",setup(plugin) {
    plugin.onResolve({filter:/^\.\/(answer-journal|puzzle-journal)\.js$/},args=>({path:args.path,namespace:"fixture"}));
    plugin.onLoad({filter:/journal\.js$/,namespace:"fixture"},args=>({resolveDir:uiDir,contents:args.path.includes("answer")
      ? `export * from "./src/answer-journal.js";
         export const pendingCardAction=async()=>null;
         export const nextSavedAnswer=async()=>null;
         export const nextOpeningAction=async()=>null;
         export const savedOpeningLeave=async()=>null;
         export const importPredecessorAnswer=async()=>{};
         export const saveAnswer=async intent=>intent;
         export const resolveAnswer=async()=>{};`
      : `export * from "./src/puzzle-journal.js";
         export const nextPuzzleCommand=async()=>null;
         export const importPuzzleCommand=async()=>{};`}));
  }}],
});
const {document,window}=parseHTML("<html><body><main></main></body></html>");
window.matchMedia=()=>Object.assign(new window.EventTarget(),{matches:true});
const restore=installBoardGeometry(window);
const journal=new Map();
const originalFetch=globalThis.fetch;
const commands=[];
let accepted=null;
let forbidden=null;
Object.assign(globalThis,{
  window,document,HTMLElement:window.HTMLElement,IS_REACT_ACT_ENVIRONMENT:true,
  requestAnimationFrame:callback=>setTimeout(callback,0),cancelAnimationFrame:clearTimeout,
  getComputedStyle:window.getComputedStyle,
  ResizeObserver:class {observe(){} disconnect(){}},
  sessionStorage:{getItem:key=>journal.get(key)??null,setItem:(key,value)=>journal.set(key,value),removeItem:key=>journal.delete(key)},
  fetch:async(path,options)=>{
    const url=new URL(path,origin);
    if (!/^\/api\/(context$|study(?:\/|$)|move-glyphs\/study\/)/.test(url.pathname)) {
      forbidden=url.pathname;
      return Response.json({error:"Forbidden optional source"}, {status:503});
    }
    const response=await originalFetch(url,options);
    if (options?.method==="POST") {
      const body=JSON.parse(options.body);
      commands.push({path:url.pathname,body});
      if (url.pathname==="/api/study/answer") {
        assert.equal(response.status,200);
        accepted=await response.clone().json();
      }
    }
    return response;
  },
});
const mod={exports:{}};
new Function("module","exports","require",bundle.text)(mod,mod.exports,createRequire(import.meta.url));
const root=createRoot(document.querySelector("main"));
async function until(predicate,label){
  for(let n=0;n<80;n++){
    if(predicate())return;
    await act(async()=>new Promise(resolve=>setTimeout(resolve,25)));
  }
  assert.fail(label+" "+document.body.textContent);
}
try{
  const {Study,Notifications}=mod.exports;
  await act(async()=>root.render(createElement(Notifications,null,createElement(Study,{sounds:{play(){},cancel(){}}}))));
  const board=()=>document.querySelector('[aria-label="Interactive chessboard"]');
  await until(()=>board()?.getAttribute("aria-disabled")==="false","Study board never issued");
  await act(async()=>playBoardMove(window,board(),"e2e4"));
  await until(()=>accepted,"No Study assessment accepted");
  assert.equal(accepted.rating,"Good");
  assert.equal(forbidden,null);
  assert.equal(commands.filter(command=>command.path==="/api/study/answer").length,1);
  assert.equal(commands.find(command=>command.path==="/api/study/answer").body.played,"e2e4");
  process.stdout.write(JSON.stringify({rating:accepted.rating,commands:commands.map(c=>c.path)})+"\n");
}finally{
  await act(async()=>root.unmount());
  restore();
}
