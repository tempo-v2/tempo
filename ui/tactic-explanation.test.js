import assert from "node:assert/strict";
import { createRequire } from "node:module";
import { test } from "node:test";
import { fileURLToPath } from "node:url";
import { build } from "esbuild";
import { parseHTML } from "linkedom";
import { Chess } from "chess.js";
import { act, createElement } from "react";
import { createRoot } from "react-dom/client";
import { installBoardGeometry, playBoardMove } from "./board-fixture.js";

async function loadExport(path, plugins = []) {
  // Scope observation to the lesson adapter, including requests to any
  // unrelated endpoint that other mounted components might also call.
  const lessonReads = [];
  const observeReads = {
    name: "observe-lesson-reads",
    setup(build) {
      build.onResolve({filter:/^\.\/api\.js$/}, args =>
        args.importer.endsWith("/tactic_explanation.jsx") ? {path:"lesson-api",namespace:"lesson"} : null);
      build.onLoad({filter:/.*/,namespace:"lesson"}, () => ({
        resolveDir: fileURLToPath(new URL("./src", import.meta.url)),
        contents: `
          export * from "./api.js";
          import { readViewWithRetry as read } from "./api.js";
          export function readViewWithRetry(path, ...args) {
            recordLessonRead("/api/" + path);
            return read(path, ...args);
          }`,
      }));
    },
  };
  const { outputFiles: [bundle] } = await build({
    plugins: [observeReads, ...plugins], absWorkingDir: fileURLToPath(new URL(".", import.meta.url)),
    stdin: { contents: 'export * from "./' + path + '"; export { Notifications } from "./src/notifications.jsx";',
      resolveDir: fileURLToPath(new URL(".", import.meta.url)) }, bundle: true, platform: "node", format: "cjs",
    external: ["react", "react-dom"], write: false, loader: { ".svg": "dataurl" },
  });
  const module = { exports: {} };
  new Function("require", "module", "exports", "recordLessonRead", bundle.text)(
    createRequire(import.meta.url), module, module.exports, path=>lessonReads.push(path));
  return { ...module.exports, lessonReads };
}

const fen = "3k4/8/3K4/2Q5/8/8/8/8 w - - 0 1";
const moves = ["c5d5","d8e8","d5g8"];
const dataset = "retained";
const sounds = { play() {}, cancel() {} };
const flights = { king: "d8", flights: ["c8","e8"], blocked: [], other_replies: 0, checkers: [],
  covered: [["d6","c7"],["d6","d7"],["d6","e7"]] };
const mate = { king: "e8", flights: [], blocked: [], other_replies: 0, checkers: ["g8"],
  covered: [["d6","d7"],["d6","e7"],["g8","f7"],["g8","d8"],["g8","f8"]] };

function frames(start, line) {
  const board = new Chess(start);
  return [null,...line].map((move,relative_ply) => {
    if (move) board.move(move);
    return { relative_ply, fen: board.fen(), balance: 0 };
  });
}
function evidence(kind, activity = 17) {
  const line = kind === "study-answer" ? moves.slice(0,1) : moves;
  const timeline = frames(fen,line);
  timeline[1].net = flights;
  if (timeline[3]) timeline[3].net = mate;
  return { dataset, kind, activity, version:1, miss_ply:0,
    lesson:{moves:line, frames:timeline, recognition:"count_escapes",pattern:{kind:"mate",distance:2,net:flights},
      contrast:{kind:"escapes_mate",distance:2,tried:"c5a5",defense:"d8e8"}} };
}

function mount(t) {
  const { document, window } = parseHTML("<html><body><main></main></body></html>");
  const restore = installBoardGeometry(window);
  window.matchMedia = () => ({matches:true});
  const globals = {document,window,HTMLElement:window.HTMLElement,IS_REACT_ACT_ENVIRONMENT:true,
    requestAnimationFrame:fn=>setTimeout(fn,0),cancelAnimationFrame:clearTimeout,
    getComputedStyle:()=>({getPropertyValue:()=>""}),sessionStorage:{getItem:()=>null},
    ResizeObserver:class {observe() {} disconnect() {}}};
  const previous = Object.fromEntries(Object.keys(globals).map(k=>[k,globalThis[k]]));
  Object.assign(globalThis,globals);
  const root = createRoot(document.querySelector("main"));
  t.after(async () => {
    await act(async () => root.unmount());
    Object.assign(globalThis,previous);
    restore();
  });
  return {root,window,board:()=>document.querySelector('[aria-label="Interactive chessboard"]'),
    panel:()=>document.querySelector(".tactic-lesson"),
    button:text=>[...document.querySelectorAll("button")].find(b=>b.textContent===text)};
}
async function until(predicate) {
  for (let i=0;i<240 && !predicate();i++) await act(()=>new Promise(resolve=>setTimeout(resolve,10)));
  assert.ok(predicate(), document.body.textContent);
}

test("mounted Study requests only the accepted single-answer decision, independently of title", async t=>{
  const {root, panel, board, button} = mount(t);
  const {Study,Notifications,lessonReads} = await loadExport("src/study.jsx");
  const reads = [];
  let current = {dataset,kind:"tactic",attempt:17,activity_mode:"single_answer",color:"white",
    fen,legal:["c5a5","c5d5"],result:null};
  t.mock.method(globalThis,"fetch",async path=>{
    if (path === "/api/study") return Response.json(current);
    if (path.startsWith("/api/tactics/explanations/")) {
      reads.push(path);
      return Response.json(evidence("study-answer"));
    }
    return Response.json(null);
  });
  let key = 0;
  const show = () => act(async()=>root.render(createElement(Notifications,null,createElement(Study,{key:++key,sounds}))));
  await show();
  await until(board);
  assert.deepEqual(reads,[]);
  for(const title of ["Skewer","Other",undefined]){
    current={...current,title,result:{rating:"Again",display_move:moves[0],answers:[moves[0]],
      correction:{step:0,fen,guide:moves[0]}}};
    await show();
    await until(panel);
    assert.match(panel().textContent,/only to c8 and e8/);
    assert.match(panel().textContent,/Qa5\+ Ke8.*no mate in one/);
    assert.equal(board().dataset.fen,fen);
    await act(async()=>button("Hide clues").click());
    assert.equal(panel(),null);
    await until(() => board().querySelector(".cg-shapes g path[filter]"));
    await act(async()=>button("Show clues").click());
    assert.ok(panel());
  }
  assert.deepEqual(lessonReads,reads);
  assert.deepEqual(reads,Array(3).fill("/api/tactics/explanations/study-answer/17?dataset=retained&miss_ply=0"));
});

test("a pending explanation cannot gate correction and the same evidence follows review",async t=>{
  const {root,window,board,panel,button}=mount(t);
  const {PuzzleBoard,lessonReads}=await loadExport("src/puzzle_play.jsx");
  const response=Promise.withResolvers(), calls=[], commands=[];
  const proof=evidence("tactics-play"), timeline=proof.lesson.frames;
  let withheld=false;
  let view={dataset,play:17,puzzle:"not-a-policy",mode:"practice",color:"white",fen,step:0,
    legal:[],last_move:null,result:{rating:"Again",game_study:"review_queued"},solution:{fen,moves},correction:{step:0,fen,guide:moves[0]}};
  t.mock.method(globalThis,"fetch",async(path,options)=>{
    if (path.startsWith("/api/tactics/explanations/")) {
      calls.push(path);
      return calls.length===1 ? response.promise : Response.json(proof);
    }
    if (path === "/api/tactics/plays/17") return withheld ?
      Response.json({code:"opening_answer_withheld"},{status:409}) : Response.json(view);
    if (!options.body) return Response.json(null);
    const body=JSON.parse(options.body);
    commands.push([path,body]);
    const step=Math.min(body.step+2,moves.length);
    return Response.json({step,fen:timeline[step].fen,guide:moves[step]??null,last_move:moves[step-1],
      playback:{before:timeline[body.step].fen,moves:moves.slice(body.step,step)}});
  });
  const render=()=>root.render(createElement(PuzzleBoard,{view,scope:"tactics",sounds,onView:next=>{view=next;render();}}));
  await act(async()=>render());
  assert.match(document.body.textContent,/Again · Queued for Study review/);
  await until(()=>board()?.getAttribute("aria-disabled")==="false");
  assert.equal(panel(),null);
  await act(async()=>playBoardMove(window,board(),moves[0]));
  await until(()=>view.correction.step===2);
  await act(async()=>response.resolve(Response.json(proof)));
  await until(panel);
  assert.match(panel().textContent,/Ke8.*Qg8# delivers mate/);
  assert.doesNotMatch(panel().textContent,/Your move/);
  await act(async()=>playBoardMove(window,board(),moves[2]));
  await until(()=>button("Review solution"));
  assert.match(panel().textContent,/Checkmate/);
  assert.match(panel().textContent,/After Qg8#/);
  await act(async()=>button("Review solution").click());
  assert.match(panel().textContent,/only to c8 and e8/);
  await act(async()=>document.querySelector('[aria-label="Next move"]').click());
  assert.match(panel().textContent,/Ke8.*Qg8#/);
  // A later blind Study decision invalidates the whole retained board.
  withheld=true;
  await act(async()=>document.dispatchEvent(new window.Event("visibilitychange")));
  await until(()=>document.body.textContent.includes("Finish the active Study"));
  assert.equal(panel(),null);
  assert.equal(board(),null);
  assert.doesNotMatch(document.body.textContent,/Qg8#/);
  withheld=false;
  await act(async()=>document.dispatchEvent(new window.Event("visibilitychange")));
  await until(panel);
  assert.match(panel().textContent,/Ke8.*Qg8#/);
  assert.deepEqual(lessonReads,calls);
  assert.deepEqual(calls,Array(3).fill("/api/tactics/explanations/tactics-play/17?dataset=retained&miss_ply=0"));
  assert.deepEqual(commands,[0,2].map(step=>["/api/tactics/plays/correction",{dataset,activity:17,step,played:moves[step]}]));
});

test("retained Practice rechecks a generated defense independently of its authorized board",async t=>{
  const {root,window,board,panel}=mount(t);
  const {PuzzleBoard,lessonReads}=await loadExport("src/puzzle_play.jsx");
  const channel=new BroadcastChannel("tempo-opening-disclosure");
  t.after(()=>channel.close());
  const view={dataset,play:17,puzzle:"test",mode:"practice",color:"white",fen,step:0,
    legal:[],last_move:null,result:{rating:"Again"},solution:{fen,moves},correction:{step:0,fen,guide:moves[0]}};
  const path="/api/tactics/explanations/tactics-play/17?dataset=retained&miss_ply=0";
  let withheld=false,plays=0,active=0,peak=0,pending;
  t.mock.method(globalThis,"fetch",async(url,options)=>{
    if(url==="/api/tactics/plays/17"){plays++;return Response.json(view);}
    if(url!==path) return Response.json(null);
    peak=Math.max(peak,++active);
    try {
      if(pending){
        pending.signal=options.signal;
        return await Promise.race([pending.promise,new Promise((_,reject)=>
          options.signal.addEventListener("abort",()=>reject(options.signal.reason),{once:true}))]);
      }
      return withheld ? Response.json({code:"opening_answer_withheld"},{status:409})
        : Response.json(evidence("tactics-play"));
    } finally {active--;}
  });
  await act(async()=>root.render(createElement(PuzzleBoard,{scope:"tactics",view,sounds,onView(){}})));
  await until(panel);
  assert.match(panel().textContent,/Qa5\+ Ke8/);
  withheld=true;
  await act(async()=>channel.postMessage(null));
  await until(()=>plays && board());
  assert.doesNotMatch(document.body.textContent,/Qa5/);
  assert.ok(!panel());
  assert.equal(board().dataset.fen,fen);
  assert.ok(lessonReads.length>=2);

  // No broadcast on settlement. The visible fallback must recover the lesson.
  withheld=false;
  await act(()=>new Promise(resolve=>setTimeout(resolve,5100)));
  await until(panel);
  assert.match(panel().textContent,/Qa5\+ Ke8/);
  const late=pending=Promise.withResolvers();
  const visibility=()=>act(async()=>document.dispatchEvent(new window.Event("visibilitychange")));
  await visibility();
  await until(()=>late.signal && board());
  assert.ok(!panel());
  document.hidden=true;
  await visibility();
  assert.ok(late.signal.aborted);
  pending=null;
  await act(async()=>late.resolve(Response.json(evidence("tactics-play"))));
  assert.ok(!panel());
  document.hidden=false;
  await visibility();
  await until(panel);
  assert.equal(peak,1);
  assert.deepEqual([...new Set(lessonReads)],[path]);
  await act(async()=>root.render(null));
  const count=lessonReads.length;
  await visibility();
  assert.equal(lessonReads.length,count);
});

test("blind, solved, covered, stale and failed puzzle reads never project clues",async t=>{
  const {root,panel} = mount(t);
  const {PuzzleBoard,lessonReads}=await loadExport("src/puzzle_play.jsx");
  const late=Promise.withResolvers(),reads=[];
  const view={dataset,play:17,puzzle:"fork",mode:"study",color:"white",fen,step:0,legal:[],last_move:null,
    result:{rating:"Again"},solution:{fen,moves},correction:{step:0,fen,guide:moves[0]}};
  t.mock.method(globalThis,"fetch",async(path,options)=>{
    if (!path.startsWith("/api/tactics/explanations/")) return Response.json(null);
    reads.push([path,options.signal]);
    return reads.length===1 ? late.promise : Response.json({}, {status:500});
  });
  const render=(change,blocked=false)=>act(async()=>root.render(createElement(PuzzleBoard,{
    view:{...view,...change},blocked,scope:"study",sounds})));
  await render({result:null,solution:null,correction:null});
  await render({result:{rating:"Good"},step:3,fen:frames(fen,moves)[3].fen,correction:null});
  await render({},true);
  assert.equal(reads.length,0);
  await render({});
  await render({play:18});
  assert.equal(reads[0][1].aborted,true);
  assert.equal(reads.length,1,"a replacement waits for the abandoned lesson transport");
  await act(async()=>late.resolve(Response.json(evidence("study-play"))));
  assert.equal(panel(),null);
  assert.match(document.body.textContent,/Correct the move/);
  assert.deepEqual(lessonReads,reads.map(([path])=>path));
  assert.deepEqual(reads.map(([path])=>path),[17,18].map(id=>"/api/tactics/explanations/study-play/"+id+"?dataset=retained&miss_ply=0"));
});

test("verify version, exact branch, legal replay and current position before composing shapes",async()=>{
  const {decodeLesson,presentLessonFrame}=await loadExport("src/tactic_lesson.js");
  const reply=evidence("study-play");
  const key=JSON.stringify([dataset,"study-play",17,0,fen,moves]);
  for (const change of [{version:2},{dataset:"old"},{activity:1},{miss_ply:2},{kind:"tactics-play"},
    {lesson:{...reply.lesson,moves:["c5d5","d8c8","d5a8"]}},{lesson:{...reply.lesson,frames:[]}}]) {
    assert.equal(decodeLesson({...reply,...change},key),null);
  }
  const lesson=decodeLesson(reply,key);
  assert.equal(presentLessonFrame(lesson,2,fen,false),null);
  assert.deepEqual(presentLessonFrame(lesson,0,fen,false).shapes.filter(s=>s.brush==="red").map(s=>s.orig),["c8","e8"]);
  const pin="4k3/8/4n3/8/3q4/2B5/8/4R2K w - - 0 1";
  const line=["c3d4"];
  const pinned=decodeLesson({...reply,lesson:{moves:line,frames:frames(pin,line),recognition:"test_defender",
    pattern:{kind:"pin",slider:"e1",front:"e6",rear:"e8",denied_retake:true}}},
    JSON.stringify([dataset,"study-play",17,0,pin,line]));
  assert.match(pinned.text,/rook on e1 pins the knight on e6 to the king on e8.*recapture on d4/);
  assert.ok(pinned.initial.some(s=>s.orig==="e1" && s.dest==="e6"));
});

test("material lessons preview guided attacks but withhold blocked discoveries",async()=>{
  const {decodeLesson,presentLessonFrame}=await loadExport("src/tactic_lesson.js");
  for (const [start,root,pattern,recognition,text,ray] of [
    ["4q3/8/8/4k3/8/8/8/R6K w - - 0 1","a1e1",
      {kind:"skewer",slider:"e1",front:"e5",rear:"e8"},"look_through_target",/king on e5.*queen on e8/,["e1","e5"]],
    ["8/q7/8/8/8/3k4/N7/R1K5 w - - 0 1","a2b4",
      {kind:"discovered_attack",slider:"a1",through:"a2",target:"a7"},"uncover_line",/clears a2.*rook on a1.*queen on a7/,["a1","a7"]],
    ["k7/4b3/8/8/1q6/8/N7/R6K w - - 0 1","a2b4",
      {kind:"discovered_check",material:[],slider:"a1",through:"a2",target:"a8"},"uncover_line",/king on a8.*take the queen/,["a1","a8"]],
    ["k7/8/8/3n4/8/8/N7/R6K w - - 0 1","a2b4",
      {kind:"discovered_check",material:["d5"],slider:"a1",through:"a2",target:"a8"},"uncover_line",/answer the check.*knight on d5/,["a1","a8"]],
    ["7k/8/8/3pP3/8/p7/8/7K w - d6 0 40","e5d6",
      {kind:"winning_exchange",target:"d6",victim:"d5",sequence:["e5d6"],gain:1},"count_trades",/pawn on d5 en passant.*gains 1 point/],
    ["8/p7/8/1Nn2r2/8/5k2/8/6K1 w - - 0 1","b5d4",
      {kind:"fork",targets:["f3","f5"]},"find_double_attack",/king on f3.*rook on f5/,["d4","f3"]],
    ["6k1/p7/8/3r4/5N2/8/8/6K1 w - - 0 1","f4d5",
      {kind:"hanging_piece",target:"d5"},"test_defender",/rook on d5.*can’t recapture/],
    ["6k1/8/4p3/3r4/5N2/8/8/6K1 w - - 0 1","f4d5",
      {kind:"winning_exchange",target:"d5",victim:"d5",sequence:["f4d5","e6d5"],gain:2},"count_trades",/Nxd5 exd5 gains 2 points/],
  ]){
    const lesson={pattern,recognition,frames:frames(start,[root]),moves:[root],contrast:null};
    const decoded=decodeLesson({...evidence("study-play"),lesson},
      JSON.stringify([dataset,"study-play",17,0,start,[root]]));
    assert.match(decoded.text,text);
    assert.equal(decoded.contrast,null);
    if(root==="e5d6"){
      assert.equal(decoded.initial[0].orig,"d5");
      assert.equal(decoded.shapes[0].orig,"d6");
    }
    if(pattern.sequence?.length===2){
      const extended=frames(start,pattern.sequence)[2];
      const invalid={...lesson,frames:{...lesson.frames,length:2,2:extended}};
      const key=JSON.stringify([dataset,"study-play",17,0,start,[root]]);
      assert.equal(decodeLesson({...evidence("study-play"),lesson:invalid},key),null);
      for(const ply of [-1,0.5,"0",2]){
        assert.equal(presentLessonFrame({...decoded,frames:[...decoded.frames,extended]},
          ply,ply===2?extended.fen:start,false),null);
      }
    }
    if(ray){
      const showsRay=ply=>presentLessonFrame(decoded,ply,lesson.frames[ply].fen,false)
        .shapes.some(s=>s.orig===ray[0] && s.dest===ray[1]);
      assert.equal(showsRay(0),pattern.kind==="fork" || pattern.kind==="skewer");
      assert.equal(showsRay(1),true);
    }
  }
});

test("uncertain Answer replays its move and lost Next retries only Next across title changes",
  {timeout:30000}, async t => {
  const {root,window,button,board,panel}=mount(t);
  // The separate Study journal suite exercises IndexedDB transaction recovery.
  // Keep actual intent serialization, delivery, correction and retry controllers here.
  const {Study,Notifications,lessonReads}=await loadExport("src/study.jsx",[{
    name:"in-memory-acknowledgement",
    setup(plugin){
      plugin.onResolve({filter:/^\.\/(answer|puzzle)-journal\.js$/},args=>({path:args.path,namespace:"fixture"}));
      plugin.onLoad({filter:/journal\.js$/,namespace:"fixture"},args=>({
        resolveDir:fileURLToPath(new URL(".",import.meta.url)),
        contents:args.path.includes("answer") ? `export * from "./src/answer-journal.js";
          export const pendingCardAction = async () => null;
          export const nextSavedAnswer = async () => null;
          export const nextOpeningAction = async () => null;
          export const savedOpeningLeave = async () => null;
          export const importPredecessorAnswer = async () => {};
          export const saveAnswer = async intent => intent;
          export const resolveAnswer = async () => {};`
          : `export * from "./src/puzzle-journal.js";
          export const nextPuzzleCommand = async () => null;
          export const importPuzzleCommand = async () => {};`,
      }));
    },
  }]);
  const prompt={dataset,kind:"tactic",attempt:17,activity_mode:"single_answer",color:"white",
    fen,legal:["c5a5","c5d5"],result:null};
  const after=frames(fen,[moves[0]])[1].fen;
  const answer={dataset,attempt:17,played:"c5a5"};
  const next={dataset,after:17};
  let title, replies, nextAttempts, trace, reads;
  t.mock.method(globalThis,"fetch",async (path,options)=>{
    const url=new URL(path,"http://tempo.test");
    if(options?.body) trace.push([path,JSON.parse(options.body)]);
    switch(url.pathname){
      case "/api/study":return Response.json(prompt);
      case "/api/context":return Response.json({dataset});
      case "/api/study/answer":
        if(!replies++) throw new TypeError("Lost Answer");
        return Response.json({rating:"Again",answers:[moves[0]],display_move:moves[0],feedback_title:title,
          correction:{step:0,fen,guide:moves[0]}});
      case "/api/study/answer-correction":
        return Response.json({step:1,fen:after,guide:null,last_move:moves[0],playback:{before:fen,moves:[moves[0]]}});
      case "/api/study/next":
        if(!nextAttempts++) throw new TypeError("Lost Next");
        return Response.json({...prompt,attempt:18});
      case "/api/tactics/explanations/study-answer/17":
        reads++;
        return Response.json(evidence("study-answer"));
      default:return Response.json(null);
    }
  });
  for(const [index,name] of ["Mate in two","Changed title",undefined].entries()){
    title=name;
    trace=[];
    reads=replies=nextAttempts=0;
    await act(async()=>root.render(createElement(Notifications,null,createElement(Study,{key:index,sounds}))));
    await until(()=>board()?.getAttribute("aria-disabled")==="false");
    await act(async()=>playBoardMove(window,board(),"c5a5"));
    await until(()=>button("Retry"));
    assert.equal(reads,0);
    await act(async()=>button("Retry").click());
    await until(panel);
    assert.match(panel().textContent,/only to c8 and e8/);
    await until(()=>board().getAttribute("aria-disabled")==="false");
    await act(async()=>playBoardMove(window,board(),"c5d5"));
    await until(()=>button("Next card"));
    await act(async()=>button("Next card").click());
    await until(()=>nextAttempts===2 && !panel());
    assert.equal(reads,1);
    assert.deepEqual(lessonReads,Array(index+1).fill("/api/tactics/explanations/study-answer/17?dataset=retained&miss_ply=0"));
    assert.deepEqual(trace,[
      ["/api/study/answer",answer],["/api/study/answer",answer],
      ["/api/study/answer-correction",{dataset,activity:17,step:0,played:"c5d5"}],
      ["/api/study/next",next],["/api/study/next",next],
    ]);
  }
});

test("en passant marks the captured pawn and then the landing square across motifs and later plies",async()=>{
  const {decodeLesson,presentLessonFrame}=await loadExport("src/tactic_lesson.js");
  for(const [start,line,pattern,recognition] of [
    ["4k3/2p5/8/3pP3/8/8/8/4R2K w - d6 0 40",["e5d6"],
      {kind:"discovered_check",material:[],slider:"e1",through:"e5",target:"e8"},"uncover_line"],
    ["6k1/3p4/8/4P2r/5N2/8/8/6K1 w - - 0 1",["f4h5","d7d5","e5d6"],
      {kind:"hanging_piece",target:"h5"},"test_defender"],
  ]){
    const lesson={pattern,recognition,frames:frames(start,line),moves:line};
    const decoded=decodeLesson({...evidence("study-play"),lesson},
      JSON.stringify([dataset,"study-play",17,0,start,line]));
    const at=ply=>presentLessonFrame(decoded,ply,lesson.frames[ply].fen,false);
    const before=at(line.length-1),after=at(line.length);
    assert.match(before.progress||before.text,/pawn on d5 en passant/);
    assert.ok(before.shapes.some(s=>s.orig==="d5" && !s.dest));
    assert.ok(after.shapes.some(s=>s.orig==="d6" && !s.dest));
  }
  const start="6k1/p7/8/3r4/3p1N2/8/4P3/6K1 w - - 0 1";
  const line=["f4d5","a7a6","e2e4","d4e3","d5e3"];
  const lesson={pattern:{kind:"hanging_piece",target:"d5"},recognition:"test_defender",
    frames:frames(start,line),moves:line};
  const decoded=decodeLesson({...evidence("study-play"),lesson},
    JSON.stringify([dataset,"study-play",17,0,start,line]));
  const rings=ply=>presentLessonFrame(decoded,ply,lesson.frames[ply].fen,false)
    .shapes.filter(s=>!s.dest).map(s=>s.orig);
  assert.deepEqual(rings(3),["e4"]);
  assert.deepEqual(rings(4),["e3"]);
});

test("the mating net includes the king's castling destination on the issued defense",async()=>{
  const {decodeLesson,presentLessonFrame}=await loadExport("src/tactic_lesson.js");
  const start="4k2r/8/R7/8/8/7Q/8/1RK5 w k - 0 1";
  const line=["a6a7","e8g8","h3h7"];
  const timeline=frames(start,line);
  const net={king:"e8",flights:["d8","f8","g8"],other_replies:7,blocked:[],checkers:[],
    covered:[["h3","d7"],["a7","e7"],["a7","f7"]]};
  timeline[1].net=net;
  timeline[3].net={king:"g8",flights:[],other_replies:0,blocked:["f8"],checkers:["h7"],
    covered:[["a7","f7"],["a7","g7"],["a7","h7"],["h7","h8"]]};
  const reply={...evidence("study-play"), lesson:{moves:line,frames:timeline,
    recognition:"count_escapes",pattern:{kind:"mate",distance:2,net}}};
  const lesson=decodeLesson(reply,JSON.stringify([dataset,"study-play",17,0,start,line]));
  const first=presentLessonFrame(lesson,0,start,false);
  assert.match(first.text,/d8, f8 and g8/);
  assert.deepEqual(first.shapes.filter(s=>s.brush==="red").map(s=>s.orig),net.flights);
  assert.match(presentLessonFrame(lesson,2,timeline[2].fen,false).progress,/O-O/);
});

test("solved full lines get one uninterrupted visible pause independent of enrichment", async t => {
  const { root, button, window } = mount(t);
  const { PuzzleBoard } = await loadExport("src/puzzle_play.jsx");
  t.mock.timers.enable({ apis: ["setTimeout"] });
  const advances = [];
  const requests = [];
  t.mock.method(globalThis, "fetch", async (path, options) => {
    requests.push([path, options?.method]);
    return Response.json(null, { status: 503 });
  });
  const solved = { dataset, play: 17, puzzle: "mate", mode: "study", color: "white",
    fen: frames(fen, moves)[3].fen, step: 3, legal: [], last_move: moves[2],
    result: { rating: "Good" }, solution: { fen, moves } };
  const render = (play, props = {}) => act(async () => root.render(createElement(PuzzleBoard, {
    view: { ...solved, play }, scope: "study", sounds, onSolved: () => advances.push(play), ...props,
  })));
  const wait = ms => act(async () => t.mock.timers.tick(ms));
  function visible(show) {
    document.hidden = !show;
    document.dispatchEvent(new window.Event("visibilitychange"));
  }
  await render(17);
  await wait(1499);
  assert.deepEqual(advances, [], "a complete result must stay visible for 1.5 seconds");
  await act(async () => button("Review solution").click());
  await wait(2000);
  await act(async () => button("Close review").click());
  await wait(1400);
  await act(async () => visible(false));
  await wait(2000);
  await act(async () => visible(true));
  await wait(1499);
  assert.deepEqual(advances, []);
  await wait(1);
  await render(17);
  await wait(2000);
  assert.deepEqual(advances, [17]);
  await render(18);
  await wait(1000);
  await render(19, { holdContinuation: true });
  await wait(2000);
  assert.deepEqual(advances, [17], "changing the activity cancels the former timer");
  await render(19);
  await wait(1500);
  assert.deepEqual(advances, [17, 19]);
  assert.ok(requests.every(([, method]) => method !== "POST"));
});

test("pack repeat shows the accepted Study effect and first play keeps its learning feedback",async t=>{
  const {root}=mount(t);
  const {PuzzleBoard}=await loadExport("src/puzzle_play.jsx");
  const view={dataset,play:19,puzzle:"fork",color:"white",fen:frames(fen,moves)[3].fen,step:3,
    legal:[],last_move:moves[2],solution:{fen,moves}};
  const render=(mode, result)=>act(async()=>root.render(createElement(PuzzleBoard,{
    view:{...view,mode,result},scope:"tactics",sounds})));
  await render("practice",{rating:"Good"});
  assert.match(document.body.textContent,/Solved · Study unchanged/);
  await render("first",{rating:"Good"});
  assert.doesNotMatch(document.body.textContent,/Study unchanged/);
  t.mock.method(globalThis,"fetch",async()=>Response.json(null));
  await act(async()=>root.render(createElement(PuzzleBoard,{
    view:{...view,mode:"practice",step:0,fen,last_move:null,result:{rating:"Again",game_study:"unavailable"},
      correction:{step:0,fen,guide:moves[0]}},scope:"tactics",sounds})));
  assert.match(document.body.textContent,/Study scheduling is unavailable/);
  assert.doesNotMatch(document.body.textContent,/Queued for Study review/);
});

test("mate clues show one blue ray per guard direction up to the blocker", async()=>{
  const {decodeLesson,presentLessonFrame}=await loadExport("src/tactic_lesson.js");
  const start="4rk2/p2p4/1p3B1P/2p2b2/2B5/8/PPP2PP1/2K1R2R w - - 0 1";
  const line=["f6g7"], timeline=frames(start,line);
  const net={king:"f8",flights:[],other_replies:0,blocked:["e8"],checkers:["g7"],
    covered:[["e1","e7"],["c4","f7"],["h6","g7"],["c4","g8"]]};
  timeline[1].net=net;
  const reply={...evidence("study-play"),lesson:{moves:line,frames:timeline,
    recognition:"count_escapes",pattern:{kind:"mate",distance:1,net}}};
  const lesson=decodeLesson(reply,JSON.stringify([dataset,"study-play",17,0,start,line]));
  for(const ply of [0,1]) for(const details of [false,true]){
    const {shapes}=presentLessonFrame(lesson,ply,timeline[ply].fen,details);
    assert.deepEqual(shapes.filter(s=>s.dest && s.brush==="blue").map(s=>s.orig+s.dest).sort(),
      ["c4g8","e1e8","h6g7"]);
    assert.ok(shapes.some(s=>s.orig==="f7" && !s.dest));
    assert.equal(shapes.some(s=>s.orig==="g7" && s.dest==="f8"),ply===1);
  }
});

test("mate guard ray continues through the king's vacated square after Re8#", async()=>{
  const {decodeLesson,presentLessonFrame}=await loadExport("src/tactic_lesson.js");
  const start="6k1/5ppp/8/8/8/8/8/K3R3 w - - 0 1";
  const line=["e1e8"], timeline=frames(start,line);
  const net={king:"g8",flights:[],other_replies:0,blocked:["f7","g7","h7"],checkers:["e8"],
    covered:[["e8","f8"],["e8","h8"]]};
  timeline[1].net=net;
  const reply={...evidence("study-play"),lesson:{moves:line,frames:timeline,
    recognition:"count_escapes",pattern:{kind:"mate",distance:1,net}}};
  const lesson=decodeLesson(reply,JSON.stringify([dataset,"study-play",17,0,start,line]));
  for(const ply of [0,1]){
    const {shapes}=presentLessonFrame(lesson,ply,timeline[ply].fen,false);
    assert.deepEqual(shapes.filter(s=>s.dest && s.brush==="blue").map(s=>s.orig+s.dest),
      ply===1 ? ["e8h8"] : []);
    assert.equal(shapes.some(s=>s.orig==="e8" && s.dest==="g8"),ply===1);
  }
});

const queenStart = "rnbqkbnr/pppp2pp/8/4p3/8/2N1p3/PPPP1PPP/R1BQKBNR w KQkq - 0 1";
function queenFork() {
  const line = ["d1h5"], timeline = frames(queenStart,line);
  timeline[1].replies = [
    {reply:"e8e7",capture:"h5e5",forced:"e7f7"},
    {reply:"g7g6",capture:"h5e5",extra_target:"h8"},
  ];
  return {...evidence("study-answer"), lesson:{moves:line,frames:timeline,
    recognition:"find_double_attack",pattern:{kind:"fork",targets:["e5","e8"]}}};
}

test("disclosed Qh5+ previews both attacks and explains each defense without changing the guide", async t=>{
  const {root,panel,board,button} = mount(t);
  const {Study,Notifications,lessonReads} = await loadExport("src/study.jsx");
  const move = "d1h5";
  const current = {dataset,kind:"tactic",attempt:17,activity_mode:"single_answer",color:"white",
    fen:queenStart,legal:[move,"d1e2"],result:{rating:"Again",display_move:move,
      answers:[move],correction:{step:0,fen:queenStart,guide:move}}};
  t.mock.method(globalThis,"fetch",async path=>Response.json(path==="/api/study" ? current :
    path.startsWith("/api/tactics/explanations/") ? queenFork() : null));
  await act(async()=>root.render(createElement(Notifications,null,createElement(Study,{sounds}))));
  await until(panel);
  assert.match(panel().textContent,/Ke7.*Qxe5\+.*forces Kf7/);
  assert.match(panel().textContent,/g6.*Qxe5\+.*rook on h8/);
  const arrows = () => board().querySelectorAll(".cg-shapes g path[filter]").length;
  await until(()=>arrows()===3);
  await act(async()=>button("Hide clues").click());
  await until(()=>arrows()===1);
  await act(async()=>button("Show clues").click());
  await until(()=>arrows()===3);
  assert.equal(board().dataset.fen,queenStart);
  assert.equal(lessonReads.length,1);
});

test("fork preview uses the disclosed landing square, and never carries replies onto later frames", async()=>{
  const {decodeLesson,presentLessonFrame} = await loadExport("src/tactic_lesson.js");
  const reply = queenFork(), line = ["d1h5","e8e7","h5e5"];
  const timeline = frames(queenStart,line);
  timeline[1].replies = reply.lesson.frames[1].replies;
  Object.assign(reply.lesson,{frames:timeline,moves:line});
  const key = JSON.stringify([dataset,"study-answer",17,0,queenStart,line]);
  const lesson = decodeLesson(reply,key);
  for (const ply of [0,1,2,3]) {
    const view = presentLessonFrame(lesson,ply,timeline[ply].fen,false);
    assert.deepEqual(view.shapes.filter(s=>s.dest && s.brush==="blue").map(s=>s.orig+s.dest),
      ply<2 ? ["h5e5","h5e8"] : []);
    assert.equal(view.replies.length,ply<2 ? 2 : 0);
  }
  assert.equal(presentLessonFrame(lesson,0,timeline[1].fen,false),null);
  timeline[1].replies[1] = timeline[1].replies[0];
  assert.deepEqual(decodeLesson(reply,key).replies,[]);
  timeline[1].replies.pop();
  assert.deepEqual(decodeLesson(reply,key).replies,[]);
  delete timeline[1].replies;
  assert.deepEqual(decodeLesson(reply,key).initial,lesson.initial);
});

test("plain checking corrections show every king escape under details without requiring a fork",async t=>{
  const {root,panel,button}=mount(t);
  const {Study,Notifications}=await loadExport("src/study.jsx");
  const start="4k3/p7/8/8/8/8/8/R6K w - - 0 1", line=["a1e1"];
  const timeline=frames(start,line);
  timeline[1].replies=["e8d7","e8d8","e8f7","e8f8"].map(reply=>({reply}));
  const current={dataset,kind:"tactic",attempt:17,activity_mode:"single_answer",color:"white",
    fen:start,legal:line,result:{rating:"Again",display_move:line[0],answers:line,
      correction:{step:0,fen:start,guide:line[0]}}};
  const reply={...evidence("study-answer"),lesson:{moves:line,frames:timeline,
    recognition:"count_escapes",pattern:{kind:"check"}}};
  t.mock.method(globalThis,"fetch",async path=>Response.json(path==="/api/study" ? current :
    path.startsWith("/api/tactics/explanations/") ? reply : null));
  await act(async()=>root.render(createElement(Notifications,null,createElement(Study,{sounds}))));
  await until(panel);
  assert.match(panel().textContent,/4 legal replies/);
  assert.doesNotMatch(panel().textContent,/Kf8/);
  await act(async()=>button("Show details").click());
  assert.match(panel().textContent,/Kd7.*Kd8.*Kf7.*Kf8/);
});

test("countercheck previews remain private and the verified material ledger survives bad enrichment", async t=>{
  const {root,panel,board,button}=mount(t);
  const {Study,Notifications,lessonReads}=await loadExport("src/study.jsx");
  const start="4kb1r/ppp2ppp/8/3r3b/3n4/3N3P/PPP1BPP1/R1BKR3 b - - 0 1", line=["h5e2"];
  const timeline=frames(start,line);
  const moves=["h5e2","e1e2","d4e2","d1e2"];
  timeline[0].outcomes=[{moves,gain:99,engine:true,mate:false},{moves,gain:2,engine:false,mate:false}];
  timeline[1].replies=[{reply:"e1e2"},{reply:"d1d2"}];
  const current={dataset,kind:"tactic",attempt:17,activity_mode:"single_answer",color:"black",
    fen:start,legal:line,result:{rating:"Again",display_move:line[0],answers:line,
      correction:{step:0,fen:start,guide:line[0]}}};
  const reply={...evidence("study-answer"),lesson:{moves:line,frames:timeline,
    recognition:"count_trades",pattern:{kind:"check"}}};
  t.mock.method(globalThis,"fetch",async path=>Response.json(path==="/api/study" ? current :
    path.startsWith("/api/tactics/explanations/") ? reply : null));
  await act(async()=>root.render(createElement(Notifications,null,createElement(Study,{sounds}))));
  await until(panel);
  assert.match(panel().textContent,/Rxe2\+ · Rook for knight \(\+2\).*knight on d4 guards e2.*answers the check/);
  assert.doesNotMatch(panel().textContent,/99|Stockfish/);
  await act(async()=>button("Show details").click());
  assert.match(panel().textContent,/Check · Bxe2.*2 legal replies.*Rxe2.*Kd2/);
  await act(async()=>button("Objective only").click());
  assert.equal(button("Kxe2"),undefined);
  for(const text of ["Show idea","Show moves","Kxe2"]) await act(async()=>button(text).click());
  assert.equal(board().dataset.fen,start);
  const boards=()=>document.querySelectorAll('[aria-label="Interactive chessboard"]');
  await until(()=>boards().length===2);
  assert.equal(boards()[1].dataset.fen,frames(start,moves).at(-1).fen);
  await act(async()=>button("Close preview").click());
  assert.equal(boards().length,1);
  assert.equal(lessonReads.length,1);
});

test("a hint follows its disclosed decision across correction and refreshed defenses, previews do not", async t=>{
  const {root,panel,button,window}=mount(t);
  const {PuzzleBoard,lessonReads}=await loadExport("src/puzzle_play.jsx");
  const proof=evidence("tactics-play");
  const timeline=proof.lesson.frames.slice(0,2);
  Object.assign(proof.lesson,{frames:timeline,moves:moves.slice(0,1)});
  const alternate=["c5d5","d8c8","d5a8"];
  timeline[0].outcomes=[{moves,gain:0,engine:false,mate:true}];
  const view={dataset,play:17,puzzle:"hint",mode:"practice",color:"white",fen,step:0,
    legal:[],last_move:null,result:{rating:"Again"},solution:{fen,moves:proof.lesson.moves},correction:{step:0,fen,guide:moves[0]}};
  const writes=[];
  t.mock.method(globalThis,"fetch",async(path,options)=>{
    if(options?.body) writes.push(path);
    return Response.json(path.startsWith("/api/tactics/explanations/") ? proof :
      path==="/api/tactics/plays/17" ? view : null);
  });
  const show=()=>act(async()=>root.render(createElement(PuzzleBoard,{scope:"tactics",view:{...view},sounds,onView(){}})));
  const click=text=>act(async()=>button(text).click());
  const refresh=async()=>{
    const n=lessonReads.length;
    await act(async()=>document.dispatchEvent(new window.Event("visibilitychange")));
    await until(()=>lessonReads.length>n && panel());
  };
  await show();
  await until(panel);
  await click("Show details");
  assert.match(panel().textContent,/only to c8 and e8/);
  await click("Qg8#");
  assert.ok(button("Close preview"));
  await click("Objective only");
  const objective=()=>{
    assert.ok(button("Show idea"));
    assert.equal(document.querySelectorAll('[aria-label="Interactive chessboard"]').length,1);
    assert.doesNotMatch(panel().textContent,/Ke8|Kc8|Qg8|Qa8|Qd5|Qa5|legal replies|Example line/);
  };
  objective();
  view.correction={step:1,fen:timeline[1].fen,guide:null,last_move:moves[0]};
  await show();
  await until(panel);
  objective();
  await click("Show idea");
  timeline[0].outcomes=[{moves:alternate,gain:0,engine:true,mate:true}];
  await refresh();
  assert.doesNotMatch(panel().textContent,/Kc8|Qa8/);
  await click("Show moves");
  await click("Qa8#");
  assert.ok(button("Close preview"));
  timeline[0].outcomes=[{moves,gain:0,engine:false,mate:true}];
  await refresh();
  assert.ok(button("Count trades"));
  assert.ok(button("Qg8#"));
  assert.equal(button("Close preview"),undefined);
  assert.deepEqual(writes,[]);
});

test("an otherwise legal example exceeding twelve plies is omitted",async()=>{
  const {decodeLesson}=await loadExport("src/tactic_lesson.js");
  const start="4k3/8/8/8/8/8/4p3/K3R3 w - - 0 1",line=["e1e2"];
  const long=[...line,"e8d7","a1b1","d7c6","b1c1","c6b5","c1d1","b5a4","d1e1","a4b4","e1f1","b4c4","f1g1"];
  const timeline=frames(start,line);
  frames(start,long);
  timeline[0].outcomes=[12,13].map(n=>({moves:long.slice(0,n),gain:1,engine:true,mate:false}));
  const reply={...evidence("study-answer"),lesson:{moves:line,frames:timeline,
    recognition:"count_escapes",pattern:{kind:"check"}}};
  const lesson=decodeLesson(reply,JSON.stringify([dataset,"study-answer",17,0,start,line]));
  assert.deepEqual(lesson.outcomes.map(x=>x.steps.length),[12]);
});

for (const level of ["Objective only", "Show idea"]) {
  test(level + " survives a played correction and automatic reply", async t=>{
    const {root,window,board,panel,button}=mount(t);
    const {PuzzleBoard}=await loadExport("src/puzzle_play.jsx");
    const proof=evidence("tactics-play"), timeline=proof.lesson.frames;
    timeline[0].outcomes=[{moves,gain:0,engine:false,mate:true}];
    let view={dataset,play:17,puzzle:"hint",mode:"practice",color:"white",fen,step:0,
      legal:[],last_move:null,result:{rating:"Again"},solution:{fen,moves},correction:{step:0,fen,guide:moves[0]}};
    const commands=[];
    t.mock.method(globalThis,"fetch",async(path,options)=>{
      if(path.startsWith("/api/tactics/explanations/")) return Response.json(proof);
      if(path==="/api/tactics/plays/17") return Response.json(view);
      if(!options.body) return Response.json(null);
      commands.push([path,JSON.parse(options.body)]);
      return Response.json({step:2,fen:timeline[2].fen,guide:moves[2],last_move:moves[1],
        playback:{before:fen,moves:moves.slice(0,2)}});
    });
    const render=()=>root.render(createElement(PuzzleBoard,{view,scope:"tactics",sounds,onView:next=>{view=next;render();}}));
    const click=text=>act(async()=>button(text).click());
    await act(async()=>render());
    await until(()=>panel() && board()?.getAttribute("aria-disabled")==="false");
    await click("Objective only");
    if(level==="Show idea") await click("Show idea");
    await act(async()=>playBoardMove(window,board(),moves[0]));
    await until(()=>view.correction.step===2 && panel());
    assert.doesNotMatch(panel().textContent,/Qd5|Ke8|Qg8|Example line|preview/);
    if(level==="Objective only") await click("Show idea");
    assert.match(panel().textContent,/Count the king’s exits/);
    await click("Show moves");
    assert.match(panel().textContent,/Ke8.*Qg8# delivers mate/);
    assert.doesNotMatch(panel().textContent,/After Qd5|only to c8 and e8|Example line|preview|Count trades|Count the king’s exits/);
    assert.equal(document.querySelectorAll('[aria-label="Interactive chessboard"]').length,1);
    await click("Objective only");
    assert.doesNotMatch(panel().textContent,/Qd5|Ke8|Qg8/);
    assert.deepEqual(commands,[["/api/tactics/plays/correction",{dataset,activity:17,step:0,played:moves[0]}]]);
  });
}
