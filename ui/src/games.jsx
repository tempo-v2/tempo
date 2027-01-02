import { useTacticalReport } from "./tactical_report.js";
import { PasteReview } from "./paste_review.jsx";
import { AnalyzeLine } from "./edit_opening.jsx";
import React, { useCallback, useEffect, useLayoutEffect, useMemo, useRef, useState } from "react";
import { AUTHORING_ATTEMPT_MS, commandAttempt, readViewWithRetry, visibleRead } from "./api.js";
import { beginCollection, advanceCollection, collectionWindow, clearGameUpload, readGameUpload, retainGameUpload, saveGameUpload } from "./game-upload-journal.js";
import { useBoardDetails } from "./exercise_layout.jsx";
import { play, position, Replay } from "./board.jsx";
import { BetterCaptures } from "./better_captures.jsx";
import { GameFeedback } from "./game_feedback.jsx";
import { More } from "./library.jsx";
import { emptyArchive, observeGameArchive } from "./game_archive.js";
import { decodeGameJobs } from "./game_job_status.js";
import { ForkReview, forkLabel } from "./fork_review.jsx";
import { TacticalTrends } from "./tactical_trends.jsx";
import { MissedTactics } from "./missed_tactics.jsx";
import { PositionNote } from "./position_note.jsx";
import { TempoDataTable } from "./tempo_data_table.jsx";

const labels = { chesscom: "Chess.com", lichess: "Lichess", pgn: "PGN", archive: "Archive scan" };

function jobLabel(job) {
  switch (job.operation) {
    case "compare_new": return "Compare repertoires";
    case "fork_new": return "Scan for forks";
    case "simple_tactics_new": return "Scan for tactics";
    case "mate_new": return "Scan for mates";
    case "mate_audit": return "Review existing game puzzles";
    case "mate_review_recovery": return "Restore saved missed mates";
    case "mate_backfill": return "Scan archive for mates";
    case "publish": return "Publish tactics";
    default:
      if (job.provider === "archive") return "Scan games";
      return Object.hasOwn(labels, job.provider) ? labels[job.provider] : "Games job";
  }
}

function jobResult(job) {
  switch (job.operation) {
    case "compare_new": return "—";
    case "publish": return `${job.found} puzzles published`;
    case "mate_audit":
    case "mate_backfill": return `${job.added} games scanned`;
    case "scan": return job.status === "done" && job.added === 0
      ? "No games completed every check" : `${job.added} games scanned`;
    case "mate_review_recovery": return `${job.found} saved missed mates restored`;
    default: return job.provider === "archive" ? `${job.found} new findings` :
      `${job.added} added · ${job.existing} already present · ${job.rejected} rejected`;
  }
}

const gameLabel = row => `${row.white} vs ${row.black}`;
const dateKey = row => row.played_on?.replaceAll(".", "-") ?? "";

export function Games({ jump, addOpening, settings, sounds, openBoard, onOpeningPatterns, onPracticeTactic }) {
  const [review, setReview] = useState(false);
  const [workspace, setWorkspace] = useState(null);
  const [game, setGame] = useState(null);
  const viewingAnalysis = Boolean(workspace && workspace.game === game);
  const [analysisContext, setAnalysisContext] = useState(null);
  const [analysisRetry, setAnalysisRetry] = useState(0);
  useLayoutEffect(() => {
    if (!viewingAnalysis) return;
    const hide = () => { if (document.hidden) setAnalysisContext(null); };
    document.addEventListener("visibilitychange", hide);
    return () => document.removeEventListener("visibilitychange", hide);
  }, [viewingAnalysis]);
  useEffect(() => {
    if (!viewingAnalysis) return;
    return visibleRead(async signal => {
      try {
        const next = await readViewWithRetry("context", signal);
        if (signal.aborted || document.hidden) return;
        if (!next?.dataset) throw new Error("Could not identify the game analysis profile.");
        if (next.dataset !== workspace.game.dataset) {
          setWorkspace(null);
          clearReplay();
          setContext(null);
          setError("The Tempo profile changed. Open the game again.");
          return;
        }
        setAnalysisContext({ workspace, dataset: next.dataset });
      } catch (error) {
        if (!signal.aborted && !document.hidden) setAnalysisContext({ workspace, error: error.message });
      }
    }, 5000, { refreshOnReturn: true });
  }, [workspace, viewingAnalysis, analysisRetry]);
  const [noteAddress, setNoteAddress] = useState(null);
  const { desktop, ref: details } = useBoardDetails(game?.id);
  const [controlsTarget, setControlsTarget] = useState(null);
  const trendJump = jump?.source === "tactical-trends";
  const [mode, setMode] = useState(trendJump ? "trends" : "games");
  const [archive, setArchive] = useState(emptyArchive);
  const archiveReader = useRef(null);
  useEffect(() => {
    if (review || mode !== "games" || viewingAnalysis) return;
    const reader = observeGameArchive(setArchive);
    archiveReader.current = reader;
    return () => {
      reader.close();
      archiveReader.current = null;
    };
  }, [mode, viewingAnalysis, review]);
  const list = { ...archive, load: append => archiveReader.current?.load(append) };
  const hasArchivedGames = list.rows.length > 0;
  const [context, setContext] = useState(null);
  const [contextRetry, setContextRetry] = useState(0);
  const dataset = context?.dataset;
  const [selection, setSelection] = useState(null);
  const visibleGame = game && (mode === "games" ? !selection : dataset && selection?.dataset === dataset);
  const [replay, setReplayPosition] = useState({ ply: 0, variation: null });
  const branch = replay.variation;
  const detail = useTacticalReport(selection?.report ?? branch?.report);
  const row = detail?.data?.rows.find(item => item.ply === (selection?.ply ?? branch?.ply) &&
    (!selection || (item.id === selection.id && (!selection.forkMove || item.movement === selection.forkMove))));
  const example = useMemo(() => {
    if (!selection || !row || !game) return null;
    if (!row.continuation) return row;
    if (game.route.moves[row.ply] !== row.played) return null;
    try {
      const root = position(game.route, row.ply);
      for (const movement of row.continuation) play(root, movement);
      return row;
    } catch { return null; }
  }, [game, selection, row]);
  const currentBranch = !branch || Boolean((!selection || example) && row?.movement === branch.movement &&
    JSON.stringify(row.continuation) === JSON.stringify(branch.continuation));
  const { ply, variation } = currentBranch ? replay : { ply: branch.ply, variation: null };
  useLayoutEffect(() => {
    if (!currentBranch && !viewingAnalysis) setReplayPosition({ ply, variation: null });
  }, [currentBranch, viewingAnalysis, ply]);

  const setPly = (ply) => {
    setReplayPosition(current => ({ ...current, ply }));
  };
  const [repertoireChoice, setRepertoireChoice] = useState(null);
  const repertoire = repertoireChoice?.game === game ? repertoireChoice?.value : null;
  const confirmRepertoire = useCallback(value => setRepertoireChoice({ game, value }), [game]);
  const [username, setUsername] = useState("");
  const [pgn, setPgn] = useState("");
  const [uploadProgress, setUploadProgress] = useState("");
  const uploadAbort = useRef(null);
  useEffect(() => () => uploadAbort.current?.abort(), []);
  const [acceptedUpload, setAcceptedUpload] = useState(null);
  const [pendingUpload, setPendingUpload] = useState(null);
  const uploadScope = useRef({ revision: 0, dataset: null });
  const importDetails = useRef(null);
  const importInteracted = useRef(false);
  const importBeforeAnalysis = useRef(null);
  const [jobs, setJobs] = useState([]);
  const [jobsError, setJobsError] = useState("");
  const [jobCommandError, setJobCommandError] = useState("");
  const [jobPending, setJobPending] = useState(false);
  const [error, setError] = useState("");
  const [busy, setBusy] = useState(false);
  const refreshJobs = useRef(null);
  const cancelReplay = useRef(null);
  const boardHeading = useRef(null);
  const forkReviewPanel = useRef(null);
  const reviewingFork = Boolean(visibleGame && example);
  useLayoutEffect(() => {
    if (reviewingFork) forkReviewPanel.current?.focus({ preventScroll: true });
  }, [game, reviewingFork]);
  useLayoutEffect(() => {
    // After interaction, the browser owns the disclosure state across refreshes.
    const disclosure = importDetails.current;
    if (!disclosure) return;
    if (importBeforeAnalysis.current !== null) {
      disclosure.open = importBeforeAnalysis.current;
      importBeforeAnalysis.current = null;
    } else if (!importInteracted.current) {
      disclosure.open = !hasArchivedGames;
    }
  }, [hasArchivedGames, viewingAnalysis]);
  function preserveImportDisclosure() {
    importInteracted.current = true;
  }
  const closeCaptureVariation = useCallback(() => {
    setReplayPosition(current => current.variation?.kind === "capture"
      ? { ply: current.variation.ply, variation: null } : current);
  }, []);
  const [replayFailure, setReplayFailure] = useState(null);
  function openReplay(selection) {
    cancelReplay.current?.();
    setReplayFailure(null);
    cancelReplay.current = visibleRead(async (signal) => {
      try {
        const query = selection.dataset ? "?" + new URLSearchParams({ dataset: selection.dataset }) : "";
        const result = await readViewWithRetry("games/archive/" + encodeURIComponent(selection.id) + query, signal);
        if (signal.aborted) return;
        if (result?.id !== selection.id || !Array.isArray(result.route?.moves) ||
            (selection.dataset && result.dataset !== selection.dataset)) {
          throw new Error("The game replay reply was incomplete.");
        }
        const targetPly = Math.min(selection.ply ?? 0, result.route.moves.length);
        setGame(result);
        setSelection(selection.report ? selection : null);
        if (selection.report && !desktop) {
          requestAnimationFrame(() => boardHeading.current?.scrollIntoView({ block: "start" }));
        }
        setReplayPosition({ ply: targetPly, variation: null });
        setReplayFailure(null);
      } catch (failure) {
        if (signal.aborted) return;
        if (failure.code === "game_dataset_changed") invalidateForkDataset();
        else setReplayFailure({ selection, message: failure.message });
      }
    });
  }
  useEffect(() => {
    if (viewingAnalysis || review) return;
    let live = true;
    let timer;
    let pending;
    let dirty = false;
    async function poll() {
      clearTimeout(timer);
      if (!live || document.hidden || pending) return;
      const request = new AbortController();
      pending = request;
      dirty = false;
      try {
        const result = await readViewWithRetry("games/jobs", request.signal);
        if (!live || request.signal.aborted) return;
        setJobs(decodeGameJobs(result));
        setJobsError("");
      } catch (error) {
        if (live && !request.signal.aborted && error.code !== "view_unavailable") setJobsError(error.message);
      } finally {
        pending = null;
        if (live && !document.hidden) timer = setTimeout(poll, dirty ? 0 : 2000);
      }
    }
    refreshJobs.current = () => {
      dirty = true;
      poll();
    };
    function visibilityChanged() {
      if (document.hidden) {
        clearTimeout(timer);
        pending?.abort();
      } else {
        refreshJobs.current?.();
      }
    }
    document.addEventListener("visibilitychange", visibilityChanged);
    poll();
    return () => {
      live = false;
      refreshJobs.current = null;
      clearTimeout(timer);
      pending?.abort();
      document.removeEventListener("visibilitychange", visibilityChanged);
    };
  }, [viewingAnalysis, review]);
  useEffect(() => {
    if ((!review && mode === "games") || viewingAnalysis) return;
    return visibleRead(async signal => {
      try {
        const next = await readViewWithRetry("context", signal);
        if (!next.dataset) throw new Error("The game archive could not be identified.");
        if (!signal.aborted) setContext({ dataset: next.dataset });
      } catch (error) {
        if (!signal.aborted) setContext(prior => prior?.dataset ? prior : { error: error.message });
      }
    }, 5000);
  }, [mode, contextRetry, viewingAnalysis, review]);
  useEffect(() => {
    if (mode !== "games") clearReplay();
  }, [dataset]);
  // Dashboard jumps address a page and ply. Its subscription reacquires the
  // solution after the Games profile check, including when retrying replay.
  const opened = useRef(null);
  const replayDataset = trendJump ? dataset : null;
  useEffect(() => {
    if (!jump || opened.current === jump || (trendJump && !replayDataset)) return;
    opened.current = jump;
    if (trendJump && jump.dataset !== replayDataset) {
      setError("The Tempo profile changed. Choose the opportunity again.");
      return;
    }
    openReplay(jump);
  }, [jump, replayDataset]);
  useEffect(() => () => cancelReplay.current?.(), []);
  function reviewPosition(target) {
    setReplayPosition({ ply: target, variation: null });
    if (!desktop) boardHeading.current?.scrollIntoView({ block: "nearest" });
  }
  function analyzeMove(target) {
    reviewPosition(target);
    openAnalysis(target, null);
  }
  function showVariation(kind, ply, movement, continuation, report) {
    setReplayPosition({ ply: ply + 1, variation: { kind, ply, movement, continuation, report } });
    if (!desktop) boardHeading.current?.scrollIntoView({ block: "nearest" });
  }
  function draftOpening(at, destination, uncoveredReply) {
    if (variation) return;
    addOpening({
      fen: game.route.fen, moves: game.route.moves.slice(0, at), start_at: at,
      source: "game", dataset: game.dataset, color: game.learner_color, destination, uncoveredReply,
    });
  }
  async function job(path, body) {
    setJobPending(true);
    setJobCommandError("");
    const unknown = "Could not confirm the game job request. Check Recent jobs before trying again.";
    try {
      const receipt = await commandAttempt(path, body);
      if (!Number.isSafeInteger(receipt?.id) || receipt.id <= 0) throw new Error(unknown);
    } catch (error) {
      setJobCommandError(error.status ? error.message : unknown);
    } finally {
      setJobPending(false);
      refreshJobs.current?.();
    }
  }
  async function uploadDataset() {
    const revision = uploadScope.current.revision + 1;
    uploadScope.current = { revision, dataset: null };
    const reply = await readViewWithRetry("context");
    if (!reply.dataset) throw new Error("The games dataset could not be identified.");
    if (uploadScope.current.revision !== revision) return null;
    const scope = { revision, dataset: reply.dataset };
    uploadScope.current = scope;
    return scope;
  }
  function showPendingUpload(command, scope) {
    if (uploadScope.current !== scope || command.dataset !== scope.dataset) return false;
    setPendingUpload(command);
    setUsername(command.username);
    setPgn(command.source ?? command.pgn);
    return true;
  }
  function releaseUpload(command, clearFields) {
    setPendingUpload(prior => prior?.dataset === command.dataset && prior.request === command.request ? null : prior);
    if (clearFields) {
      setUsername(value => value === command.username ? "" : value);
      setPgn(value => value === (command.source ?? command.pgn) ? "" : value);
    }
  }
  async function restoreUpload(event) {
    if (!event.currentTarget.open || busy) return;
    try {
      const scope = await uploadDataset();
      if (!scope) return;
      const saved = await readGameUpload(scope.dataset);
      if (uploadScope.current !== scope) return;
      if (saved) showPendingUpload(saved, scope);
      else if (pendingUpload && pendingUpload.dataset !== scope.dataset) releaseUpload(pendingUpload, true);
    } catch (error) {
      setError(error.message);
    }
  }
  async function submitUpload(event) {
    event.preventDefault();
    setBusy(true);
    setAcceptedUpload(null);
    setError("");
    let scope;
    let command;
    try {
      scope = await uploadDataset();
      if (!scope) return;
      if (pendingUpload && pendingUpload.dataset !== scope.dataset) {
        releaseUpload(pendingUpload, true);
        const saved = await readGameUpload(scope.dataset);
        if (saved) showPendingUpload(saved, scope);
        throw new Error("The games dataset changed.");
      }
      const uploadUsername = pendingUpload?.username ?? username.trim();
      if (!pendingUpload) {
        if (!/^[a-zA-Z0-9_-]{1,80}$/.test(uploadUsername)) throw new Error("Enter a valid PGN player name.");
        if (!(pgn instanceof Blob) && !pgn.trim()) throw new Error("Enter games PGN.");
      }
      if (pendingUpload?.source || (!pendingUpload && (pgn instanceof Blob || new Blob([pgn]).size > 4194304))) {
        const controller = new AbortController();
        uploadAbort.current = controller;
        const signal = controller.signal;
        command = pendingUpload ?? await beginCollection(scope.dataset, uploadUsername,
          pgn instanceof Blob ? pgn : new Blob([pgn]), signal,
          (bytes, size) => setUploadProgress("Indexing games " + Math.floor(100 * bytes / size) + "%"));
        if (!command.source || command.username !== uploadUsername) {
          showPendingUpload(command, scope);
          throw new Error("Confirm the previous upload first.");
        }
        while (command) {
          signal.throwIfAborted();
          if (!showPendingUpload(command, scope)) return;
          const part = await collectionWindow(command);
          const label = "Batch " + (command.index + 1) + " of " + command.windows.length;
          let receipt;
          for (let retry = 0; ; retry++) {
            signal.throwIfAborted();
            if (uploadScope.current !== scope) return;
            setUploadProgress(label + (retry ? " · waiting for the importer" : ""));
            try { receipt = await commandAttempt("games/uploads", part, AUTHORING_ATTEMPT_MS); break; }
            catch (failure) {
              if (failure.code !== "staging_unavailable" || retry >= 30) throw failure;
              await new Promise(resolve => setTimeout(resolve, 2000));
            }
          }
          if (!Number.isSafeInteger(receipt?.id) || receipt.id <= 0 ||
              receipt.request !== part.request || receipt.dataset !== part.dataset) {
            throw new Error("Retry to confirm the current games batch.");
          }
          const complete = command;
          command = await advanceCollection(complete);
          if (!command && uploadScope.current === scope) {
            releaseUpload(complete, true);
            setAcceptedUpload(scope);
            refreshJobs.current?.();
          }
        }
        return;
      }
      command = pendingUpload
        ? await retainGameUpload(pendingUpload)
        : await saveGameUpload(scope.dataset, uploadUsername, pgn);
      if (!showPendingUpload(command, scope)) return;
      if ((pendingUpload && command.request !== pendingUpload.request) ||
          command.username !== uploadUsername || command.pgn !== pgn) {
        throw new Error("A previous PGN upload is awaiting confirmation. Retry it first.");
      }
      const receipt = await commandAttempt("games/uploads", command, AUTHORING_ATTEMPT_MS);
      if (!Number.isSafeInteger(receipt?.id) || receipt.id <= 0 ||
          receipt.request !== command.request || receipt.dataset !== command.dataset) {
        throw new Error("The games upload outcome is unknown. Retry to confirm.");
      }
      if (uploadScope.current === scope) setAcceptedUpload(scope);
      await clearGameUpload(command);
      if (uploadScope.current === scope) {
        releaseUpload(command, true);
        refreshJobs.current?.();
      }
    } catch (error) {
      if (!scope || uploadScope.current === scope) {
        if (command && error.code === "game_dataset_changed") releaseUpload(command, true);
        const refused = command && error.status === 422 && error.code === "game_upload_payload_rejected" &&
          error.dataset === command.dataset && error.request === command.request;
        if (command && !command.source && (error.code === "game_upload_conflict" || refused)) {
          try {
            await clearGameUpload(command);
            if (uploadScope.current === scope) releaseUpload(command, false);
          } catch (cleanupError) {
            error = cleanupError;
          }
        }
        if (!scope || uploadScope.current === scope) setError(error.message);
      }
    } finally { setBusy(false); setUploadProgress(""); }
  }
  function chooseUploadFile(event) {
    const file = event.target.files?.[0];
    if (file) setPgn(file);
    event.target.value = "";
  }
  function clearReplay() {
    setNoteAddress(null);
    cancelReplay.current?.();
    setReplayFailure(null);
    setGame(null);
    setSelection(null);
    setReplayPosition({ ply: 0, variation: null });
  }
  function invalidateForkDataset() {
    clearReplay();
    setContext(null);
    setContextRetry(n => n + 1);
  }
  function chooseArchive(next) {
    if (next === mode) return;
    clearReplay();
    setContext(null);
    setArchive(emptyArchive);
    setMode(next);
  }
  const scan = jobs.find(entry => entry.operation === "scan");
  const notePly = variation?.ply ?? ply;
  const examplePly = example?.ply;
  const exampleMove = example?.movement;
  const reviewRoute = useMemo(() => variation && game ? {
    fen: game.route.fen, moves: [...game.route.moves.slice(0, variation.ply), ...(variation.continuation ?? [variation.movement])],
  } : game?.route, [variation, game]);
  const previousLearnerPly = useMemo(() => {
    if (!game || variation || !ply) return -1;
    const first = position(game.route, 0).turn() === game.learner_color[0] ? 0 : 1;
    return ply - ((ply - 1) % 2 === first ? 1 : 2);
  }, [game, variation, ply]);
  const exampleSan = useMemo(() => exampleMove && game
    ? play(position(game.route, examplePly), exampleMove).san : "", [exampleMove, examplePly, game]);
  const playedSan = useMemo(() => examplePly !== undefined && game
    ? play(position(game.route, examplePly), game.route.moves[examplePly]).san : "", [examplePly, game]);
  const tacticLine = useMemo(() => {
    if (!game || !example?.continuation) return null;
    const board = position(game.route, example.ply);
    return example.continuation.map(movement => play(board, movement).san).join(" ");
  }, [example, game]);
  function openAnalysis(at, hypothetical) {
    // Library accepts an ordinary replay draft, never a recommendation
    // stripped of the live report that authorized it.
    const route = hypothetical ? reviewRoute : game.route;
    cancelReplay.current?.();
    importBeforeAnalysis.current = importDetails.current?.open ?? null;
    setAnalysisContext(null);
    setWorkspace({ game, ply: at, reportVariation: Boolean(hypothetical), line: {
      dataset: game.dataset, id: game.id, color: game.learner_color, route,
      repertoire_id: repertoire?.id,
    } });
  }
  if (review && !dataset) return <section aria-label="Review a game">
    <button onClick={() => setReview(false)}>Back to Games</button>
    {context?.error ? <p role="alert">{context.error} <button onClick={() => setContextRetry(n => n + 1)}>Retry</button></p>
      : <p role="status">Checking your library…</p>}
  </section>;
  if (review) return <PasteReview key={dataset} dataset={dataset} sounds={sounds} close={() => setReview(false)} />;
  if (viewingAnalysis && visibleGame) {
    const authorized = Boolean(currentBranch && !document.hidden && analysisContext?.workspace === workspace &&
      analysisContext.dataset === game.dataset);
    return <><AnalyzeLine authorized={authorized}
      line={workspace.line} playedRoute={workspace.game.route} startPly={workspace.ply} sounds={sounds} backLabel="Back to game"
      onBack={() => setWorkspace(null)} onAuthor={workspace.reportVariation ? undefined : route => {
        if (!authorized || document.hidden) return;
        addOpening({ ...route, source: "game", dataset: game.dataset, color: game.learner_color, destination: repertoire });
      }} onAuthorComparison={workspace.reportVariation ? undefined : route => {
        if (!authorized || document.hidden || route.dataset !== game.dataset) return;
        addOpening({ ...route, source: "game" });
      }} />
      {!authorized && <section aria-label="Game analysis">
        <p role={analysisContext?.error ? "alert" : "status"}>{!currentBranch
          ? detail?.error ?? (detail ? "The selected tactic has changed." : "Checking the selected tactic…")
          : analysisContext?.error ?? "Checking the game analysis profile…"}</p>
        {analysisContext?.error && <button onClick={() => { setAnalysisContext(null); setAnalysisRetry(value => value + 1); }}>Retry profile check</button>}
        {!currentBranch ? <button onClick={() => setWorkspace(null)}>Back to game</button>
          : <button onClick={() => { clearReplay(); setWorkspace(null); }}>Back to games</button>}
      </section>}
    </>;
  }
  return <section aria-label="Games">
    <div className="page-heading">
      <h1>Games</h1>
      <button onClick={() => { clearReplay(); setContext(null); setReview(true); }}>Review a game</button>
      <button onClick={onOpeningPatterns}>Opening Patterns</button>
    </div>
    {visibleGame && noteAddress?.game === game.id && noteAddress.dataset === game.dataset &&
      <PositionNote address={noteAddress} onClose={() => setNoteAddress(null)} />}
    <div className={visibleGame ? "split" : "split list-only"}>
      <div>{visibleGame && <>
        {!desktop && <h2 ref={boardHeading}>{game.white} vs {game.black}</h2>}
        <Replay sounds={sounds} route={reviewRoute} color={game.learner_color} ply={ply} onPly={setPly}
          threatScope={JSON.stringify([game.dataset, game.id])}
          controlsTarget={controlsTarget}>
          <div className="controls">
            <button disabled={Boolean(variation)} onClick={() => draftOpening(ply)}>Add line from board position</button>
            {notePly < game.route.moves.length && <button type="button"
              onClick={() => setNoteAddress({ dataset: game.dataset, game: game.id, ply: notePly })}>
              {variation ? "Note on original move" : "Position note"}
            </button>}
            {game.source_url && <a href={game.source_url} target="_blank" rel="noreferrer">Original game</a>}
          </div>
          {previousLearnerPly >= 0 &&
            <button className="primary" type="button" onClick={() => analyzeMove(previousLearnerPly)}>
              Review my previous move
            </button>}
          <button type="button" onClick={() => openAnalysis(ply, variation)}>Analyze position</button>
        </Replay>
      </>}</div>
      <div ref={details} tabIndex={desktop ? 0 : undefined} role="region" aria-label="Game details">
        {desktop && visibleGame && <h2>{game.white} vs {game.black}</h2>}
        {visibleGame && selection && !example && <p role="status">{detail?.error ??
          (detail ? "This tactic is no longer on the selected page." : "Checking the selected tactic…")}</p>}
        {visibleGame && example && <section aria-label={example.trendOutcome ? "Tactical opportunity" : example.motif ? "Review missed tactic" : "Review fork"} tabIndex={-1} ref={forkReviewPanel}>
          <h3>{example.motif ?? forkLabel(example.piece)}{example.trendOutcome && " · " + example.trendOutcome}</h3>
          <p>{example.trendOutcome ? (exampleSan ? "Verified move · " + exampleSan : "No saved solution move") : tacticLine ?? (`Verified fork move · ${exampleSan}`)}{example.material_gain && ` · +${example.material_gain} material`}</p>
          <div className="controls">
            <button onClick={() => reviewPosition(example.ply)}>{example.motif ? "Before your move" : "Before the fork"}</button>
            <button aria-pressed={!variation && ply > example.ply}
              onClick={() => reviewPosition(example.ply + 1)}>Played continuation · {playedSan}</button>
            {example.movement && <button aria-pressed={Boolean(variation)} onClick={() =>
              showVariation(example.motif ? "tactic" : "fork", example.ply, example.movement, example.continuation)}>{example.motif ? "Show tactic" : "Correct fork"} · {exampleSan}</button>}
            {example.exercise && onPracticeTactic && <button onClick={() => onPracticeTactic({
              ...example.exercise, dataset: game.dataset, game: game.id, ply: example.ply,
              motif: example.motif,
            })}>Practice tactic</button>}
          </div>
        </section>}
        {visibleGame && <div ref={setControlsTarget} />}
        {visibleGame && !selection && <BetterCaptures key={JSON.stringify([game.dataset, game.id])}
          game={game} variation={variation} onReview={reviewPosition}
          onShow={(ply, movement, report) => showVariation("capture", ply, movement, undefined, report)} onReset={closeCaptureVariation} />}
        {visibleGame && !selection && !variation && <GameFeedback key={game.id} game={game} ply={ply} onPly={reviewPosition}
          retained={repertoireChoice?.value} onSelect={confirmRepertoire} onAddLine={draftOpening} onAnalyze={analyzeMove} />}
        <h2>Game archive</h2>
        <details className="game-import" ref={importDetails} onToggle={restoreUpload} onPointerDownCapture={preserveImportDisclosure}
          onFocusCapture={preserveImportDisclosure} onClickCapture={preserveImportDisclosure}>
          <summary>Import games</summary>
          {openBoard && <p><button type="button" onClick={openBoard}>Review PGN in Openings before importing</button></p>}
          {["chesscom", "lichess"].map((provider) => <div key={provider} className="provider">
            <strong>{labels[provider]}</strong>
            <button disabled={jobPending} onClick={() => job("games/jobs", { provider, operation: "all" })}>Import all games</button>
            <button disabled={jobPending} onClick={() => job("games/jobs", { provider, operation: "new" })}>Import new games</button>
          </div>)}
          <button onClick={settings}>Set provider usernames</button>
          <form onSubmit={submitUpload}>
            <label>PGN player name<input required readOnly={busy || !!pendingUpload} value={username} onInput={(e) => setUsername(e.target.value)} /></label>
            <label>Games PGN<textarea required={!(pgn instanceof Blob)} readOnly={busy || !!pendingUpload}
              value={pgn instanceof Blob ? "" : pgn} onInput={(e) => setPgn(e.target.value)} /></label>
            {pgn instanceof Blob && <p>{pgn.name || "Games PGN"} · {pgn.size.toLocaleString()} bytes</p>}
            {uploadProgress && <p role="status">{uploadProgress}</p>}
            <label>Upload games PGN<input type="file" disabled={busy || !!pendingUpload} accept=".pgn,text/plain" onChange={chooseUploadFile} /></label>
            <button className="primary" disabled={busy}>{pendingUpload ? "Retry PGN import" : "Import PGN"}</button>
          </form>
        </details>
        {acceptedUpload && acceptedUpload === uploadScope.current && <p role="status">PGN upload accepted. Follow the import in Recent jobs. Imported games appear in All games.</p>}
        {replayFailure && <p className="error" role="alert">{replayFailure.message}{" "}
          <button onClick={() => openReplay(replayFailure.selection)}>Retry replay</button></p>}
        <div className="controls view-switch" role="group" aria-label="Archive motif">
          <button aria-pressed={mode === "games"} onClick={() => chooseArchive("games")}>All games</button>
          <button aria-pressed={mode === "forks"} onClick={() => chooseArchive("forks")}>Forks</button>
          <button aria-pressed={mode === "missed"} onClick={() => chooseArchive("missed")}>Missed tactics</button>
          <button aria-pressed={mode === "trends"} onClick={() => chooseArchive("trends")}>Tactical trends</button>
          <button disabled={jobPending} onClick={() => job("games/jobs", { provider: "archive", operation: "scan" })}>Scan archive</button>
        </div>
        {mode !== "trends" && <p>Scan archive checks openings and selected tactics. The count includes only games that completed every check. Other mistakes can go undetected.</p>}
        {mode === "trends" && dataset && <TacticalTrends key={dataset} dataset={dataset}
          selected={example} retained={selection?.report} open={openReplay} onDatasetChanged={invalidateForkDataset} />}
        {scan && mode !== "trends" && mode !== "missed" && <p role="status">{scan.status === "done" ? `Archive scan complete · ${jobResult(scan)}`
          : scan.status === "failed" ? "Archive scan failed. See Recent jobs."
          : "Scanning archive…"}</p>}
        {mode === "forks" && dataset && <ForkReview key={dataset} dataset={dataset}
          selected={example} retained={selection?.report} open={openReplay} onFilter={clearReplay} onDatasetChanged={invalidateForkDataset} />}
        {mode === "missed" && dataset && <MissedTactics key={dataset} dataset={dataset}
          selected={example} retained={selection?.report} open={openReplay} onDatasetChanged={invalidateForkDataset} />}
        {mode !== "games" && !dataset && (context?.error
          ? <p role="alert">{context.error}{" "}<button onClick={() => {
            setContext(null); setContextRetry(n => n + 1);
          }}>Retry</button></p>
          : <p role="status">Loading archive…</p>)}
        {mode === "games" && <>
          {!list.rows.length && !list.busy && !list.error && <p>No games imported yet.</p>}
          {list.rows.length > 0 && <TempoDataTable label="Game archive" rows={list.rows}
            rowKey={row => row.id} columnOrder={["game", "played"]} maxRows={20} sortable
            columns={{
              game: {
                label: "Game",
                compare: (a, b) => gameLabel(a).localeCompare(gameLabel(b)),
                render: row => <button type="button" aria-pressed={game?.id === row.id}
                  className={game?.id === row.id ? "selected" : undefined} onClick={() => {
                    cancelReplay.current?.();
                    setReplayFailure(null);
                    setGame(row);
                    setSelection(null);
                    setReplayPosition({ ply: 0, variation: null });
                    if (!desktop) window.scrollTo(0, 0);
                  }}>{gameLabel(row)}</button>,
              },
              played: { label: "Played on", compare: (a, b) => dateKey(a).localeCompare(dateKey(b)),
                render: row => row.played_on || "Unknown" },
            }} />}
          <More list={list} />
        </>}
        {error && <p className="error" role="alert">{error}</p>}
        {jobCommandError && <p className="error" role="alert">{jobCommandError}</p>}
        {jobsError && <p className="error" role="alert">{jobsError}</p>}
        {jobs.length > 0 && <details><summary>Recent jobs</summary>
          <TempoDataTable label="Recent jobs" rows={jobs} rowKey={row => row.id}
            columnOrder={["job", "status", "result", "action"]} maxRows={20} sortable
            columns={{
              job: { label: "Job", compare: (a, b) => jobLabel(a).localeCompare(jobLabel(b)), render: jobLabel },
              status: { label: "Status", compare: (a, b) => a.status.localeCompare(b.status), render: row => row.status },
              result: { label: "Result", render: row => <>
                {jobResult(row)}
                {row.error && <p className="error">{row.error}</p>}
              </> },
              action: { label: "Action", render: row => row.status === "failed" &&
                <button type="button" disabled={jobPending} onClick={() => job(`games/jobs/${row.id}/retry`, {})}>Retry</button> },
            }} />
        </details>}
      </div>
    </div>
  </section>;
}
