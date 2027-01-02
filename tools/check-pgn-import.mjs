// Exercise the production browser collection reader and a disposable native server.
import { spawn, execFileSync } from "node:child_process";
import { once } from "node:events";
import { mkdtemp, rm } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join, resolve } from "node:path";
import { createServer } from "node:net";
import { setTimeout as wait } from "node:timers/promises";
import assert from "node:assert/strict";
import { gameRanges, moveText, pgnBatches } from "../ui/src/pgn_records.js";

const binary = resolve(process.argv[2] ?? "target/debug/tempo");
const dir = await mkdtemp(join(tmpdir(), "tempo-pgn-"));
const database = join(dir,"test.sqlite3");
const query = sql => JSON.parse(execFileSync("sqlite3",["-readonly","-json", database,sql],{encoding:"utf8"}) || "[]");
const listener = createServer();
listener.listen(0,"127.0.0.1");
await once(listener, "listening");
const {port}=listener.address();
await new Promise(resolve => listener.close(resolve));
const base = "http://127.0.0.1:" + port + "/api/";
let child;
async function start() {
  child=spawn(binary,["serve",database,String(port)],{stdio:"inherit"});
  for(let i=0;i<200;i++){
    if (child.exitCode!==null) throw Error("Tempo exited");
    try {return await (await fetch(base+"context")).json();} catch {await wait(100);}
  }
  throw Error("Tempo did not start");
}
async function stop(){
  if(child && child.exitCode===null) {
    const exit=once(child,"exit");
    child.kill("SIGTERM");
    await exit;
  }
}
async function post(path,body,expected=200,attempt=0) {
  const res=await fetch(base+path,{method:"POST",headers:{"Content-Type":"application/json"},body:JSON.stringify(body),signal:AbortSignal.timeout(60000)});
  const raw=await res.text();
  if (path==="games/uploads" && res.status===503 && JSON.parse(raw).code==="staging_unavailable" && attempt<5) {
    console.log("Retrying the same Games window after temporary capacity pressure",attempt+1);
    await wait(2000);
    return post(path,body,expected,attempt+1);
  }
  assert.equal(res.status,expected,path+" "+raw.slice(0,400));
  return JSON.parse(raw);
}
try {
  const {dataset}=await start();
  const moves=["e4","d4","c4","Nf3","Nc3","a3","a4","b3","b4","c3","d3","e3","f3","f4","g3","g4","h3","h4"];
  const sample = (i,size) => {
    const start='[White "Learner"]\n[Black "Other'+i+'"]\n[Result "1-0"]\n\n1. '+moves[i%moves.length]+' {';
    const end='} c5 2. a'+(i%moves.length===5?'4':i%moves.length===6?'5':'3')+' e6 1-0\n\n';
    return start+"x".repeat(size-start.length-end.length)+end;
  };
  const blob=new Blob(Array.from({length:200},(_,i)=>sample(i,512*1024)));
  assert.equal(blob.size,104857600);
  const ranges=await Array.fromAsync(gameRanges(blob));
  assert.equal(ranges.length,200);
  const final=await moveText(blob.slice(ranges.at(-1).start));
  const game=await post("games/preview-pgn",{pgn:final});
  assert.equal(game.black,"Other199");
  await post("tactics/import-options",{pgn:final,include_starts:true});
  const routes=new Map();
  for await (const {start,end} of pgnBatches(blob)) {
    const pgn=await moveText(blob.slice(start,end));
    const result=await post("openings/pgn",{pgn,collection:true});
    for(const r of result.routes) routes.set(r.moves.join(" "),r);
  }
  assert.equal(routes.size,moves.length);
  const [route,...variations]=routes.values();
  const save={dataset,request:crypto.randomUUID(),name:"Taimanov",color:"black",start_at:0,route,variations,destination:{kind:"new"}};
  const saved=await post("openings",save);
  assert.deepEqual(await post("openings",save),saved);
  assert.equal(query("SELECT count(*) AS n FROM authored_openings")[0].n,moves.length);
  const conflict={...save,request:crypto.randomUUID(),destination:{kind:"existing",repertoire_id:saved.repertoire.id},variations:[{...route,moves:["e2e4","e7e5"]}]};
  const rejection=await post("openings",conflict,409);
  assert.equal(rejection.code,"opening_reply_conflict");
  assert.equal(rejection.replies.branch,1);
  assert.equal(query("SELECT count(*) AS n FROM authored_openings")[0].n,moves.length);
  const repeated=["g1f3","g8f6","f3g1","f6g8"];
  const long={...save,name:"Long",request:crypto.randomUUID(),route:{...route,moves:Array(1200).fill(repeated).flat()},variations:[]};
  const longSaved = await post("openings",long);
  const page = await fetch(base+"openings/repertoires/"+longSaved.repertoire.id+"/black/lines?dataset="+dataset);
  assert.equal(page.status,200,"Browse long repertoire");
  assert.deepEqual((await page.json())[0].route.moves,long.route.moves);
  assert.equal(query("SELECT max(json_array_length(route,'$.moves')) AS n FROM authored_openings")[0].n,4800);
  console.log("100 MiB openings and final game/puzzle preview passed, 4800 plies saved");
  await stop();
  assert.equal((await start()).dataset,dataset);
  assert.deepEqual(await post("openings",save),saved);
  assert.equal(query("SELECT count(*) AS n FROM authored_openings")[0].n,moves.length+1);
  console.log("Restart and receipt replay passed");
  const mixed = await post("openings/pgn", {collection:true, pgn:
    '1. d4 d5 *\n\n[SetUp "1"]\n[FEN "rnbqkbnr/pppppppp/8/8/4P3/8/PPPP1PPP/RNBQKBNR b KQkq - 0 1"]\n\n1... c5 *'});
  assert.equal(mixed.routes.length,2);
  assert.notEqual(mixed.routes[0].fen,mixed.routes[1].fen);
  const separate = {...save, name:"Different starts", request:crypto.randomUUID(),
    route:mixed.routes[0], variations:mixed.routes.slice(1)};
  await post("openings",separate);
  assert.equal(query("SELECT count(*) AS n FROM authored_openings")[0].n,moves.length+3);
  console.log("Mixed starting positions published together");
  let jobs=0;
  async function archive(pgn) {
    const cmd={dataset,username:"Learner",request:crypto.randomUUID(),pgn};
    const receipt=await post("games/uploads",cmd);
    assert.equal(receipt.request,cmd.request);
    for(let i=0;i<1200;i++) {
      const [job]=query("SELECT status,rejected FROM jobs WHERE id="+Number(receipt.id));
      if(job.status==="done") {assert.equal(job.rejected,0);break;}
      assert.notEqual(job.status,"failed");
      assert.ok(i<1199,"Job unfinished");
      await wait(100);
    }
    jobs++;
  }
  for await (const {start,end} of pgnBatches(blob)) {
    await archive(await blob.slice(start,end).text());
  }
  assert.equal(query("SELECT count(*) AS archived FROM games")[0].archived,200);
  console.log("100 MiB Games import passed",jobs,"jobs",query("SELECT count(*) AS archived FROM games"));
  const extended = '[White "Learner"]\n[Black "Extended"]\n\n'+
    Array.from({length:300},(_,n)=>(2*n+1)+". Nf3 Nf6 "+(2*n+2)+". Ng1 Ng8").join(" ")+" 1/2-1/2";
  await archive(extended);
  assert.equal(query("SELECT count(*) AS n FROM games WHERE length(game_ir)>2213")[0].n,1);
  console.log("1200-ply game archived");
  const annotated=sample(201,100*1024*1024);
  await archive(annotated);
  assert.equal(query("SELECT count(*) AS archived FROM games")[0].archived,202);
  console.log("100 MiB single Games upload archived");
} finally {
  await stop();
  await rm(dir,{recursive:true,force:true});
}
