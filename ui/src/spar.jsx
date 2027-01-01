import React, { useEffect, useEffectEvent, useRef, useState } from "react";
import { ChessBoard, moveSquares, position, play } from "./board.jsx";
import { useWorkspaceAnalysis, WorkspaceTools } from "./opening_workspace.jsx";
import { automaticAttempt, commandAttempt, readView, readWorkspaceView, visibleRead, visibleOpeningReport } from "./api.js";
import { useRepertoirePages } from "./repertoire_pages.js";

const blank = color => ({ id: crypto.randomUUID(), color, repertoire: "", name: "", moves: [], revision: 0 });
const query = (dataset, color, args = {}) => "spar?" + new URLSearchParams({ dataset, color, ...args });
function settleJournal(key, command) {
  try {
    const saved = JSON.parse(sessionStorage.getItem(key));
    if (saved?.request === command.request && saved.dataset === command.dataset) sessionStorage.removeItem(key);
  } catch {}
}

function PositionAnalysis({ game, route, dataset }) {
  const analysis = useWorkspaceAnalysis({ game, route, dataset, active: true });
  return <WorkspaceTools game={game} analysis={analysis} dataset={dataset} comparison={false}/>;
}

function RepertoireChoices({dataset, color, value, onChange}) {
  const { rows: books, more, busy, error, load } = useRepertoirePages(0, Boolean(dataset), color, dataset);
  return <>
    <label>Repertoire <select value={value} onChange={e=>onChange(e.target.value)}>
      <option value="">Choose repertoire</option>
      {value && !books.some(book=>book.id===value) && <option value={value}>Selected repertoire</option>}
      {books.map(book=><option key={book.id} value={book.id}>{book.example_line}</option>)}
    </select></label>
    {!value && books.length === 1 && <button type="button" onClick={() => onChange(books[0].id)}>Use {books[0].example_line}</button>}
    {more && <button disabled={busy} onClick={()=>load(true)}>More repertoires</button>}
    {error && <button disabled={busy} onClick={()=>load(error.append)}>Retry repertoires</button>}
  </>;
}

function RoutePicker({ dataset, draft, moves, onMoves, onBasis, onManual, refresh }) {
  const [page, setPage] = useState(null);
  const [retry, setRetry] = useState(0);
  const key = JSON.stringify([dataset, draft.repertoire, draft.color, moves, refresh, retry]);
  const current = page?.key === key ? page : null;
  useEffect(() => {
    onBasis(null);
    if (!dataset || !draft.repertoire) return;
    const clear = () => { setPage(null); onBasis(null); };
    return visibleOpeningReport(async signal => {
      try {
        const reply = await readWorkspaceView("openings/browse", signal, { key: "spar/route", timeoutMs: 2000, data: {
          dataset, projection:"prefix", moves, book: {id:draft.repertoire,color:draft.color}
        } });
        if (signal.aborted) return;
        const book = reply.kind === "prefix" && reply;
        if (!book || book.matched !== moves.length || !book.spar_basis) {
          onBasis(null);
          setPage({key, error:"Saved route changed or is unavailable. Go back or refresh."});
          return;
        }
        setPage({key, book});
        onBasis(book.spar_basis);
      } catch {
        if (signal.aborted) return;
        onBasis(null);
        setPage({key,error:"Route unavailable. Refresh to continue."});
      }
    }, 5000, clear).stop;
  }, [key]);
  const board = current?.book ? position({fen:"",moves}) : null;
  return <>
    {board && <>
      <ChessBoard game={board} orientation={draft.color} learnerColor={draft.color} identity="spar-route-picker" lastMove={moveSquares(moves.at(-1))}
        locked={!current.book.next.length || moves.length>=64} legal={moves.length<64?current.book.next:[]}
        onMove={movement=>onMoves([...moves,movement])}/>
      <p>{board.history().join(" ") || "Initial position"}</p>
      {moves.length<64 && current.book.next.map(move=><button key={move} onClick={()=>onMoves([...moves,move])}>
        {board.moves({verbose:true}).find(candidate=>candidate.lan===move)?.san}</button>)}
    </>}
    {current?.error && <p role="status">{current.error}</p>}
    {!current && draft.repertoire && <p role="status">Checking saved route…</p>}
    <button disabled={!moves.length} onClick={()=>onMoves(moves.slice(0,-1))}>Previous move</button>
    <button onClick={()=>setRetry(n=>n+1)}>Refresh route</button>
    <button onClick={onManual}>Enter a custom line</button>
  </>;
}

function scoreLabel(score) {
  if (!score) return "Unavailable";
  if (score.kind === "mate") return `Mate for ${score.winner} in ${score.moves}`;
  return `${score.white > 0 ? "+" : ""}${(score.white / 100).toFixed(2)}`;
}

function NamedDeparture({ game, dataset, onReplay }) {
  const [note, setNote] = useState(null);
  useEffect(() => visibleOpeningReport(async signal => {
    try {
      const value = await readWorkspaceView(query(dataset, game.line.color, {game:game.id, departure:true}), signal, { key: "spar/departure" });
      if (!signal.aborted && value.game === game.id && value.revision === game.revision) setNote(value);
    } catch (error) {
      if (!signal.aborted) setNote({unavailable:true, withheld:error.code === "opening_answer_withheld"});
    }
  }, 3000, () => setNote(null)).stop, [dataset, game.id, game.revision, game.line.color]);
  if (!note) return null;
  if (note.unavailable) return <p>{note.withheld ? "Finish the active Study exercise to view the named line." : "Departure unavailable."}</p>;
  const ply = note.departure;
  return <p>Named-line departure {ply === null ? "None" : <button onClick={()=>onReplay(ply)}>
    Played {play(position(game.route, ply), game.route.moves[ply]).san}, expected {play(position(game.route, ply), note.expected).san} · Review ply {ply+1}
  </button>}</p>;
}

function GameReview({ dataset, game, onReplay, exactMates, conceal }) {
  const [review, setReview] = useState(null);
  const [request, setRequest] = useState(null);
  const offered = useRef(null);
  useEffect(() => {
    let admissions = 0;
    // The server offers automatic work at first commit. Only a button
    // press can request another generation, even after a cold restart.
    let settled = !request || offered.current === request;
    const clear = () => {
      if (document.hidden) settled = true;
      setReview(null);
      conceal();
    };
    return visibleOpeningReport(async signal => {
      const address = {dataset, game:game.id};
      const pause = () => new Promise(resolve=>{
        const timer=setTimeout(finish,1000);
        function finish(){clearTimeout(timer);signal.removeEventListener("abort",finish);resolve();}
        signal.addEventListener("abort",finish,{once:true});
      });
      try {
        const load = async () => {
          const value = await readWorkspaceView("spar/review?" + new URLSearchParams(address), signal, { key: "spar/review", timeoutMs: 3000 });
          if(signal.aborted)return null;
          if(value.game!==game.id || value.revision!==game.revision)throw Error("Review changed");
          return value;
        };
        if (admissions || settled) {
          const saved=await load();
          if(signal.aborted)return;
          if(saved) {
            setReview(saved);
            if (settled || saved.status !== "not_started") { settled = true; return; }
          }
        }
        let admission;
        while (admissions<4 && !signal.aborted) {
          admissions++;
          offered.current = request;
          settled = true;
          const reply = await readWorkspaceView("spar/review", signal, {
            key: "spar/review/start", timeoutMs: 5000,
            data: { ...address, ...(request.generation > 0 && { retry_generation: request.generation }) },
          }).catch(()=>({status:"unavailable"}));
          if(signal.aborted)return;
          admission=reply.status;
          settled = admission !== "busy" || admissions === 4;
          if(Number.isInteger(reply.generation))setReview(previous=>({...previous,status:reply.status,generation:reply.generation}));
          do {
            const value=await load();
            if(!value)return;
            setReview({...value,admission});
            if(value.status==="pending"){settled=true;await pause();continue;}
            if (!settled && value.status === "not_started") { await pause(); break; }
            settled=true;
            return;
          } while(!signal.aborted);
        }
      } catch (error) {
        if(!signal.aborted) {
          conceal();
          settled=true;
          setReview(previous=>({generation:previous?.generation,
            status:error.code==="opening_answer_withheld" ? "withheld" : "failed"}));
        }
      }
    }, 3000, clear).stop;
  }, [dataset,game.id,game.revision,request]);
  const status = review?.status;
  const moments = review?.moments ?? [];
  const grouped = new Map(moments.map(moment=>[moment.ply,moment]));
  const additionalMates=[];
  for (const mate of exactMates ?? []) {
    const proof={source:"exact",status:"complete",distance:1,missed:true,routes:mate.solutions.map(move=>[move])};
    if (grouped.has(mate.ply)) grouped.set(mate.ply,{...grouped.get(mate.ply),mate:proof});
    else if(grouped.size<6)grouped.set(mate.ply,{ply:mate.ply,learner:true,played:mate.played,mate:proof});
    else additionalMates.push(mate);
  }
  const san = (ply, movement) => {
    const board = position(game.route,ply);
    return board.moves({verbose:true}).find(move=>move.lan===movement)?.san ?? movement;
  };
  return <section aria-label="Game review">
    <h3>Key moments</h3>
    {!review || status==="pending" ? <p role="status">Preparing report… {review?.processed ?? 0} / {review?.total ?? game.route.moves.length}</p> : null}
    {review?.evaluation && <>
      <p>Stockfish · {review.evaluation.checked} / {review.evaluation.eligible} eligible moves checked
        {review.evaluation.eligible===0 ? " · No eligible moves" : ` · ${review.evaluation.status}`}</p>
      <p>Short mates · {review.short_mates.checked} / {review.short_mates.eligible} learner moves checked · {review.short_mates.status}</p>
      <p>Captures, forks, pins, skewers and discoveries · {review.material_tactics.checked} / {review.material_tactics.eligible} learner moves checked · {review.material_tactics.status}</p>
      {review.material_tactics.pending_roots_expected>0 && <p>Pending restricted roots · {review.material_tactics.pending_roots_checked} / {review.material_tactics.pending_roots_expected}</p>}
      <p>Exchange qualification unavailable.</p>
      {Object.entries(review.evaluation.failures??{}).map(([reason,count])=><p key={reason}>{count} evaluation {reason.replaceAll("_"," ")}</p>)}
      {Object.entries(review.material_tactics.failures??{}).map(([reason,count])=><p key={reason}>{count} tactics {reason.replaceAll("_"," ")}</p>)}
    </>}
    {status==="withheld" && <p role="status">Finish the active Study exercise to view these moments.</p>}
    {status && !["pending","complete","capped","withheld"].includes(status) && <>
      <p role="status">{review.admission==="busy" ? "Analysis is busy." : "Analysis is incomplete."}</p>
      <button onClick={()=>setRequest({generation:review.generation})}>
        {status==="not_started" && !request ? "Start analysis" : "Retry analysis"}
      </button>
    </>}
    {status==="capped" && <p>Scan limit reached · first {review.total} of {review.game_plies} plies reviewed.</p>}
    {status==="complete" && !grouped.size && <p>No qualifying moments in this scan.</p>}
    {["Your missed opportunities","Maia’s mistakes","Opportunities you converted"].map((label,index)=>{
      const rows = [...grouped.values()].filter(moment=>index===2 ? moment.converted : !moment.converted && moment.learner===(index===0)).sort((a,b)=>a.ply-b.ply);
      return rows.length ? <div key={label}><h4>{label}</h4>{rows.map(moment=><article key={moment.ply}>
        <p>{Math.floor(moment.ply/2)+1}{moment.ply%2 ? "…" : "."} {san(moment.ply,moment.played)}
          {moment.mate?.missed && ` · Missed mate in ${moment.mate.distance}`}{moment.material?.finding && ` · ${moment.material.finding.motif}`}</p>
        {(moment.evaluation?.significant || moment.converted) && <p>{moment.converted ? "Best-scored move" : "Stronger alternative"} {san(moment.ply,moment.evaluation.best.first_move)} · {scoreLabel(moment.evaluation.played.score)} → {scoreLabel(moment.evaluation.best.score)}
          {" · "}{moment.evaluation.engine} depth {moment.evaluation.depth}, all legal roots</p>}
        {moment.evaluation?.significant && !moment.evaluation?.continuation_depth && <p>Restricted continuation unavailable. {moment.evaluation.continuation?.length===1 ? "Quick evaluation supplies the first move only." : "Quick evaluation line available."}</p>}
        {moment.evaluation?.continuation_depth && <p>Illustrative continuation · depth {moment.evaluation.continuation_depth}, restricted alternative</p>}
        {moment.material?.finding && <p>Qualified alternatives {moment.material.finding.answers.map(move=>san(moment.ply,move)).join(", ")}
          {" · "}{moment.material.engine} depth {moment.material.finding.qualification_depth}, restricted-root comparison</p>}
        {moment.mate?.missed && <p>Qualified alternatives {moment.mate.routes.map(route=>san(moment.ply,route[0])).join(", ")}</p>}
        <button onClick={()=>onReplay(moment.ply)}>Review position</button>
        {(moment.material?.finding?.moves || moment.mate?.routes?.[0] || moment.evaluation?.illustration || moment.evaluation?.continuation)?.length>0 &&
          <button onClick={()=>onReplay(moment.ply,moment.material?.finding?.moves ?? moment.mate?.routes?.[0] ?? moment.evaluation?.illustration ?? moment.evaluation?.continuation,
            !moment.material?.finding?.moves && moment.mate?.source === "exact" ? "exact" : "engine")}>Review continuation</button>}
      </article>)}</div>:null;
    })}
    {additionalMates.length>0&&<details><summary>{additionalMates.length} more exact mate-in-one misses</summary>
      {additionalMates.map(mate=><p key={mate.ply}>Move {Math.floor(mate.ply/2)+1} · {san(mate.ply,mate.played)} <button onClick={()=>onReplay(mate.ply)}>Review position</button></p>)}
    </details>}
  </section>;
}

export function Spar({ onOpenings, initialRoute, onInitialRouteUsed } = {}) {
  const [dataset, setDataset] = useState(null);
  const [color, setColor] = useState("white");
  const [catalog, setCatalog] = useState({ lines: [], games: [] });
  const [draft, setDraft] = useState(null);
  const [text, setText] = useState("");
  const [picker, setPicker] = useState(false);
  const [routeMoves, setRouteMoves] = useState([]);
  const [routeBasis, setRouteBasis] = useState(null);
  const [routeRefresh, setRouteRefresh] = useState(0);
  function chooseRouteMoves(moves) {
    setRouteBasis(null);
    setRouteMoves(moves);
  }
  useEffect(() => {
    if (!dataset || !initialRoute) return;
    if (dataset === initialRoute.dataset) {
      setColor(initialRoute.color);
      setDraft({...blank(initialRoute.color), repertoire:initialRoute.repertoire, name:initialRoute.name ?? ""});
      chooseRouteMoves(initialRoute.moves);
      setPicker(true);
    }
    onInitialRouteUsed?.();
  }, [dataset, initialRoute]);
  const [selected, setSelected] = useState("");
  const [game, setGame] = useState(null);
  const [ply, setPly] = useState(null);
  const [reviewRoute, setReviewRoute] = useState(null);
  const concealContinuation = useEffectEvent(source => {
    if (reviewRoute?.source !== source) return;
    setReviewRoute(null);
    setPly(null);
    setAnalysisOpen(false);
  });
  const [pending, setPending] = useState(null);
  const [recoveryGame, setRecoveryGame] = useState(null);
  const [busy, setBusy] = useState(false);
  const [opponentStatus, setOpponentStatus] = useState(null);
  const [error, setError] = useState("");
  const [delivery, setReport] = useState(null);
  const report = delivery?.game === game?.id && delivery?.revision === game?.revision &&
    delivery?.dataset === dataset ? delivery.report : null;
  const [reportBusy, setReportBusy] = useState(false);
  const [analysisOpen, setAnalysisOpen] = useState(false);
  const [lineAfter, setLineAfter] = useState("");
  const [gameAfter, setGameAfter] = useState("");
  const timer = useRef(null);
  const reportDelivery = useRef(null);
  const evidenceDelivery = useRef(null);
  const resumeDelivery = useRef(null);
  const listDelivery = useRef(null);
  const resumed = useRef(null);
  const inFlight = useRef(false);
  const mounted = useRef(true);
  const view = useRef(null);
  view.current = { dataset, color, game: game?.id, revision:game?.revision };
  const journal = dataset && "tempo-spar-command:" + dataset;
  const visibleLines = catalog.lines.filter(line=>line.color===color);
  const existingLine = picker && routeBasis && draft?.revision === 0 && visibleLines.find(line =>
    line.repertoire === draft.repertoire && line.name === draft.name.trim() &&
    line.moves.length === routeMoves.length && line.moves.every((move, index) => routeMoves[index] === move));
  const selectedLine = visibleLines.find(line=>line.id===selected);
  const editHidden = draft?.revision > 0 && !visibleLines.some(line =>
    !line.withheld && line.id===draft.id && line.revision===draft.revision &&
    JSON.stringify(line.moves)===JSON.stringify(draft.moves));
  const route = reviewRoute ?? game?.route ?? { fen: "", moves: [] };
  const displayedPly = ply ?? route.moves.length;
  const board = position(route, displayedPly);
  const learnerTurn = game && !game.result && board.turn() === game.line.color[0];
  const canMove = learnerTurn && !busy && !pending && ply === null;


  useEffect(() => {
    mounted.current = true;
    const abort = new AbortController();
    readView("context", abort.signal).then(value => setDataset(value.dataset)).catch(e => {
      if (!abort.signal.aborted) setError(e.message);
    });
    return () => {
      mounted.current = false;
      abort.abort();
      for (const delivery of [resumeDelivery, evidenceDelivery]) delivery.current?.abort();
    };
  }, []);
  function refresh() { listDelivery.current?.invalidate(); }
  useEffect(() => {
    if (!dataset || game) return;
    const clear = () => setCatalog(previous => ({...previous,
      lines:previous.lines.map(line=>({...line,moves:[],withheld:true}))}));
    clear();
    const delivery = visibleOpeningReport(async signal => {
      try {
        const value = await readWorkspaceView(query(dataset, color, {line_after:lineAfter,game_after:gameAfter}), signal, { key: "spar/catalog" });
        if (!signal.aborted) setCatalog(value);
      } catch (error) {
        if (!signal.aborted) { clear(); setError(error.message); }
      }
    }, 3000, clear);
    listDelivery.current = delivery;
    return () => { delivery.stop(); listDelivery.current = null; };
  }, [dataset, color, lineAfter, gameAfter, Boolean(game)]);
  useEffect(() => {
    if (!journal) return;
    try { setPending(JSON.parse(sessionStorage.getItem(journal))); } catch {}
  }, [journal]);
  useEffect(() => {
    if (canMove) {
      timer.current = { started: performance.now(), interrupted: document.hidden || (resumed.current?.id === game.id && resumed.current.revision === game.revision) };
      resumed.current = null;
    } else timer.current = null;
    const hide = () => { if (timer.current && document.hidden) timer.current.interrupted = true; };
    document.addEventListener("visibilitychange", hide);
    return () => document.removeEventListener("visibilitychange", hide);
  }, [game?.id, game?.revision, canMove]);

  function adopt(next, allowNew = false, recovered = false) {
    if (!mounted.current) return;
    if (!allowNew && (view.current.game !== next.id || view.current.revision > next.revision)) return;
    if (recovered) {
      resumed.current = !next.result && position(next.route).turn() === next.line.color[0]
        ? {id:next.id,revision:next.revision} : null;
    }
    setGame(prior => allowNew || (prior?.id === next.id && prior.revision <= next.revision) ? next : prior);
    if (allowNew) { setPly(null); setReviewRoute(null); setRecoveryGame(null); }
  }
  function closeForRecovery(id, message) {
    if (!mounted.current) return;
    setGame(null); setPly(null); setReviewRoute(null); setRecoveryGame(id); setError(message);
  }
  async function latest(id, signal) {
    const next = await readView(query(dataset, color, { game:id }), signal);
    if (next.id !== id || !Number.isInteger(next.revision) || !Array.isArray(next.route?.moves)) throw new Error("Invalid game response");
    return next;
  }
  async function send(action, retry = false) {
    if (inFlight.current || !dataset) return;
    inFlight.current = true;
    resumeDelivery.current?.abort();
    const command = retry ? action : { ...action, dataset, request: crypto.randomUUID() };
    setPending(command); setBusy(true); setError("");
    try {
      sessionStorage.setItem(journal, JSON.stringify(command));
      const result = await commandAttempt("spar", command, 5000);
      if (result?.kind === "rejected") {
        settleJournal(journal,command);
        if (!mounted.current) return;
        setPending(null);
        if (command.game) {
          try { adopt(await latest(command.game), true, true); }
          catch { closeForRecovery(command.game, "Command rejected. Refresh the saved game to continue."); return; }
        } else { setSelected(""); void refresh(); if (command.route_basis) { setRouteBasis(null); setRouteRefresh(n=>n+1); } }
        setError(result.error);
        return;
      }
      if (result?.request !== command.request || result.dataset !== dataset) throw new Error("Unknown command outcome");
      const lineCommand = command.kind === "save_line" || command.kind === "delete_line";
      if (!lineCommand && result.id !== (command.game ?? command.request)) throw new Error("Unknown game receipt");
      settleJournal(journal,command);
      if (!mounted.current) return;
      setPending(null);
      if (command.kind === "save_line") { setDraft(null); setSelected(result.id); }
      else if (command.kind === "delete_line") { setDraft(null); setSelected(""); }
      else {
        // Exact retries may return an earlier revision. Reconcile separately
        // from the already confirmed command before offering another move.
        if (retry) {
          try { adopt(await latest(result.id),true,true); }
          catch { closeForRecovery(result.id, "Command accepted. Refresh the saved game to continue."); }
        } else adopt(result,true);
      }
      if (!retry && command.kind === "move" && !result.result && !document.hidden && !evidenceDelivery.current) {
        const abort = new AbortController();
        evidenceDelivery.current = abort;
        void automaticAttempt("spar/evidence", "spar/evidence",{dataset,game:result.id,ply:result.route.moves.length-1},3000,abort.signal)
          .catch(()=>{}).finally(()=>{if(evidenceDelivery.current===abort)evidenceDelivery.current=null;});
      }
      if (lineCommand) void refresh();
    } catch (e) {
      if (mounted.current) setError(e.message);
    } finally {
      inFlight.current = false;
      if (mounted.current) setBusy(false);
    }
  }

  useEffect(() => {
    setOpponentStatus(null);
    if (!dataset || !game || game.result || learnerTurn || pending || busy) return;
    const id = game.id, revision = game.revision;
    const command = { kind:"opponent", dataset, request:crypto.randomUUID(), game:id, revision };
    // Revalidate on every new visible interval. The retry deadline belongs
    // to this turn and survives cancellation of its visible timer.
    let reloadOnEntry = document.hidden;
    let attempted = false;
    let retryAt;
    let delay = 1000;
    function scheduleRetry() {
      retryAt = Date.now() + delay;
      delay = Math.min(delay * 2, 10000);
    }
    const current = signal => !signal.aborted && !inFlight.current &&
      view.current.dataset === dataset && view.current.game === id && view.current.revision === revision;
    const pause = (signal, remaining) => new Promise(resolve => {
      const timer = setTimeout(finish, remaining);
      function finish() {
        clearTimeout(timer);
        signal.removeEventListener("abort", finish);
        resolve();
      }
      signal.addEventListener("abort", finish, {once:true});
    });
    return visibleRead(async signal => {
      let needsReload = reloadOnEntry;
      reloadOnEntry = true;
      while (current(signal) && !document.hidden) {
        if (needsReload) {
          // An interrupted delivery may already have committed. Reconcile the
          // addressed game before another inference, even after phone sleep.
          try {
            const next = await latest(id, signal);
            if (!current(signal)) return;
            if (next.revision !== revision || next.result || position(next.route).turn() === next.line.color[0]) {
              adopt(next, false, true);
              return;
            }
            needsReload = false;
            if (attempted && retryAt === undefined) scheduleRetry();
          } catch {
            if (current(signal)) closeForRecovery(id, "Maia outcome unknown. Refresh the saved game to continue.");
            return;
          }
        }
        if (retryAt !== undefined) {
          setOpponentStatus("retrying");
          const remaining = Math.min(10000, retryAt - Date.now());
          if (remaining > 0) await pause(signal, remaining);
        }
        if (!current(signal) || document.hidden) return;
        retryAt = undefined;
        setOpponentStatus("waiting"); setError("");
        attempted = true;
        try {
          const result = await automaticAttempt("spar/opponent", "spar", command, 12000, signal);
          if (!current(signal)) return;
          if (result?.kind === "opponent_unavailable") {
            scheduleRetry();
          } else {
            if (result?.request !== command.request || result.dataset !== dataset || result.id !== id) {
              throw new Error(result?.kind === "rejected" ? result.error : "Unknown Maia outcome");
            }
            adopt(result);
            return;
          }
        } catch (e) {
          if (!current(signal)) return;
          setError(e.message);
          // Reconcile immediately on uncertain delivery, before waiting to retry.
          needsReload = true;
        }
      }
    }, undefined, {refreshOnReturn:true});
  }, [dataset, game?.id, game?.revision, game?.result, pending, busy, learnerTurn]);

  async function resume(id) {
    if (inFlight.current || pending) return;
    resumeDelivery.current?.abort();
    const abort = new AbortController();
    resumeDelivery.current = abort;
    try {
      setError("");
      const next = await latest(id, abort.signal);
      if (abort.signal.aborted) return;
      adopt(next, true, true);
    } catch (e) {
      if (!abort.signal.aborted) setError(e.message);
    }
  }
  function edit(line) {
    setPicker(false); setRouteBasis(null); setDraft(line); setText(line.moves.join(" "));
  }
  let preview = null;
  if (draft && !editHidden) {
    try { preview = position({ fen:"", moves:text.trim().split(/\s+/).filter(Boolean) }); } catch {}
  }
  function move(movement) {
    const t = timer.current;
    const timing = t && !t.interrupted ? { status:"active", ms:Math.round(performance.now()-t.started) } : {status:t?.interrupted ? "interrupted" : "unknown"};
    void send({kind:"move",game:game.id,revision:game.revision,movement,timing});
  }
  useEffect(() => {
    setReport(null);
    setAnalysisOpen(false);
    setReportBusy(false);
    if (!dataset || !game?.result) return;
    const address = {dataset, game:game.id, revision:game.revision};
    const subscription = visibleOpeningReport(async signal => {
      const current = () => !signal.aborted && Object.keys(address).every(key => view.current[key] === address[key]);
      try {
        const result = await readWorkspaceView("spar/report", signal, { data: { dataset, game: address.game }, timeoutMs: 3000 });
        if (result?.game !== address.game || result.revision !== address.revision) throw new Error("Report unavailable");
        if (current()) setReport({...address, report:result});
      } catch (error) {
        if (current()) concealContinuation("exact");
        if (current()) setReport({...address, report:error.code === "opening_answer_withheld" ? {withheld:true} : {failed:true}});
      } finally {
        if (current()) setReportBusy(false);
      }
    }, 3000, () => {
      concealContinuation("exact");
      setReport(null);
      setReportBusy(!document.hidden);
    });
    setReportBusy(!document.hidden);
    reportDelivery.current = subscription;
    return () => {
      subscription.stop();
      reportDelivery.current = null;
    };
  }, [dataset, game?.id, game?.revision, game?.result]);

  function finding(label, value) {
    if (!value) return null;
    const status = {unknown:"Unknown",no_departure:"No identified departure",departure:"Different from saved learner reply",no_saved_continuation:"No saved continuation"}[value.status] ?? value.status;
    return <p>{label} · {status} {value.ply !== undefined && <button onClick={()=>{ setReviewRoute(null); setPly(value.ply); setAnalysisOpen(true); }}>Review ply {value.ply+1}</button>}</p>;
  }
  return <section>
    <h1>Spar against Maia{game && <> · {game.line.name}</>}</h1>
    {error && <p role="alert">{error}</p>}
    {pending && !busy && <button onClick={() => send(pending,true)}>Retry saved request</button>}
    {recoveryGame && !game && <button disabled={busy || Boolean(pending)} onClick={()=>resume(recoveryGame)}>Refresh saved game</button>}
    {!game && <>
      <label>Side <select disabled={busy || Boolean(pending)} value={color} onChange={e=>{setColor(e.target.value);setSelected("");setDraft(null);setLineAfter("");}}>
        <option value="white">White</option><option value="black">Black</option>
      </select></label>
      <p>Rehearse your moves from memory. Maia replies along the saved line until it ends or you deviate. Then play freely.</p>
      {onOpenings && !draft && <p>
        <button className="primary" disabled={busy || Boolean(pending)} onClick={onOpenings}>Use a saved opening</button>
        {" "}Choose View saved lines, then Play this line vs computer.
      </p>}
      {!draft && visibleLines.length > 0 && <>
        <label>Saved Spar line <select value={selected} onChange={e=>setSelected(e.target.value)}>
          <option value="">Choose a line</option>{visibleLines.map(line=><option key={line.id} value={line.id}>{line.name}</option>)}
        </select></label>
        {visibleLines.length === 51 && <button onClick={()=>{setLineAfter(visibleLines.at(-1).id);setSelected("");}}>More lines</button>}
        <button disabled={!selectedLine || busy || Boolean(pending)} onClick={()=>send({kind:"start",line:selectedLine.id,color,line_revision:selectedLine.revision})}>Start game</button>
        <button disabled={!selectedLine || selectedLine.withheld} onClick={()=>edit(selectedLine)}>Edit line</button>
      </>}
      {!draft && lineAfter && <button onClick={()=>{setLineAfter("");setSelected("");}}>First lines</button>}
      {!draft && <details>
        <summary>Build a different starting line</summary>
        <button onClick={()=>{ edit(blank(color)); chooseRouteMoves([]); setPicker(true); }}>Choose repertoire line</button>
        <button onClick={()=>edit(blank(color))}>Create custom line</button>
      </details>}
      {editHidden && <p role="status">Checking access to the saved line. <button onClick={()=>setDraft(null)}>Cancel</button></p>}
      {draft && !editHidden && <div>
        {existingLine ? <p>This line is already saved. <button className="primary" disabled={busy || Boolean(pending)}
          onClick={() => { setSelected(existingLine.id); setDraft(null); }}>Use existing Spar line</button></p> : <>
          <p>{draft.name.trim() && draft.repertoire ? "Save this line for computer games, then choose Start game." : "Enter a name and choose a repertoire to enable saving."}</p>
          {picker && <button className="primary" disabled={!routeBasis || !draft.name.trim() || !routeMoves.length || busy || Boolean(pending)}
            onClick={()=>send({kind:"save_line",route_basis:routeBasis,line:{...draft,moves:routeMoves}})}>Save as Spar line</button>}
        </>}
        <label>Name <input value={draft.name} onChange={e=>setDraft({...draft,name:e.target.value})}/></label>
        <RepertoireChoices key={JSON.stringify([dataset,draft.color])} dataset={dataset} color={draft.color}
          value={draft.repertoire} onChange={repertoire=>{setDraft({...draft,repertoire}); if(picker)chooseRouteMoves([]);}}/>
        {picker ? <>
          <p>You can adjust the line by playing both sides or using the move buttons below the board.</p>
          <RoutePicker dataset={dataset} draft={draft} moves={routeMoves} onMoves={chooseRouteMoves}
            onBasis={setRouteBasis} refresh={routeRefresh} onManual={()=>{setPicker(false);setText("");setRouteBasis(null);}}/>
        </> : <>
        <label>Play both sides on the board or enter moves as coordinates (e.g. e2e4 e7e5) <input value={text} onChange={e=>setText(e.target.value)}/></label>
        {preview ? <ChessBoard game={preview} orientation={color} learnerColor={color} identity="spar-preview" lastMove={moveSquares(text.trim().split(/\s+/).at(-1))}
          locked={preview.isGameOver()} legal={preview.moves({verbose:true}).map(m=>m.from+m.to+(m.promotion??""))}
          onMove={movement=>setText(value=>[value.trim(),movement].filter(Boolean).join(" "))}/> : <p>Invalid move sequence</p>}
        <button disabled={!preview || !draft.name || !draft.repertoire || !text.trim() || busy || Boolean(pending)} onClick={()=>send({kind:"save_line",line:{...draft,moves:text.trim().split(/\s+/)}})}>Save line</button>
        <button disabled={!text.trim()} onClick={()=>setText(text.trim().split(/\s+/).slice(0,-1).join(" "))}>Remove last line move</button>
        </>}
        <button onClick={()=>setDraft(null)}>Cancel</button>
        {draft.revision > 0 && <button disabled={busy || Boolean(pending)} onClick={()=>send({kind:"delete_line",line:draft.id,revision:draft.revision})}>Remove line</button>}
      </div>}
      <h2>Saved games</h2>
      {catalog.games.map(g=><p key={g.id}><button disabled={busy || Boolean(pending)} onClick={()=>resume(g.id)}>{g.name} · {g.result ?? "Resume"}</button></p>)}
      {catalog.games.length === 51 && <button onClick={()=>setGameAfter(catalog.games.at(-1).id)}>More games</button>}
      {gameAfter && <button onClick={()=>setGameAfter("")}>First games</button>}
    </>}
    {game && <>
      {!game.result && <p className="spar-guidance">Rehearse from memory. You can play any legal move.</p>}
      <p>{game.result ?? (learnerTurn ? "Your move" : opponentStatus === "retrying" ? "Maia is busy. Retrying automatically…" : "Waiting for Maia…")}</p>
      <div className="spar-game-board"><ChessBoard game={board} identity={game.id} orientation={game.line.color} learnerColor={game.line.color} lastMove={moveSquares(route.moves[displayedPly - 1])} legal={canMove ? board.moves({verbose:true}).map(m=>m.from+m.to+(m.promotion??"")) : []} locked={!canMove} onMove={move} timeline={game.result ? {seek:setPly,ply:ply??route.moves.length,end:route.moves.length} : undefined}/></div>
      {!game.result && <>
        {learnerTurn && game.draw_claim && <button disabled={busy || Boolean(pending)} onClick={()=>send({kind:"claim_draw",game:game.id,revision:game.revision})}>Claim draw</button>}
        <button disabled={busy || Boolean(pending)} onClick={()=>send({kind:"finish",game:game.id,revision:game.revision,resign:false})}>End early for review</button>
        <button disabled={busy || Boolean(pending)} onClick={()=>send({kind:"finish",game:game.id,revision:game.revision,resign:true})}>Resign</button>
      </>}
      {game.result && <>
        <h3>Replay</h3>
        {reviewRoute && <button onClick={()=>{setReviewRoute(null);setPly(null);}}>Return to game replay</button>}
        <button onClick={()=>setPly(Math.max(0,(ply??route.moves.length)-1))}>Previous</button>
        <span> {ply??route.moves.length} / {route.moves.length} </span>
        <button onClick={()=>setPly(Math.min(route.moves.length,(ply??route.moves.length)+1))}>Next</button>
        <button onClick={()=>setAnalysisOpen(value=>!value)}>{analysisOpen?"Close analysis":"Analyze position"}</button>
        {analysisOpen && <PositionAnalysis dataset={dataset} game={board} route={{...route,moves:route.moves.slice(0,ply??route.moves.length)}}/>}
        <NamedDeparture key={JSON.stringify([dataset,game.id,game.revision])} dataset={dataset} game={game}
          onReplay={index=>{setReviewRoute(null);setPly(index);setAnalysisOpen(false);}}/>
        {reportBusy && <p role="status">Preparing report…</p>}
        {report?.withheld && <p role="status">Finish the active Study exercise to view the repertoire report.</p>}
        {report?.failed && <><p>Report unavailable.</p><button onClick={()=>reportDelivery.current?.invalidate()}>Retry report</button></>}
        <GameReview conceal={()=>concealContinuation("engine")} key={game.id} dataset={dataset} game={game} exactMates={report?.tactics?.missed}
          onReplay={(ply,continuation,source)=>{
            setReviewRoute(continuation?{...game.route,source,moves:[...game.route.moves.slice(0,ply),...continuation]}:null);
            setPly(ply);setAnalysisOpen(true);
          }}/>
        {report && !report.failed && !report.withheld && <>
          {finding("Learner repertoire",report.learner)}
          {finding("Opponent continuation",report.opponent)}
          <p>Mate-in-one check · {report.tactics.status === "complete" ? "Complete" : "Partial"}</p>

        </>}
      </>}
      <button disabled={busy || Boolean(pending)} onClick={()=>{setGame(null);setPly(null);setReviewRoute(null);}}>Saved games</button>
    </>}
  </section>;
}
