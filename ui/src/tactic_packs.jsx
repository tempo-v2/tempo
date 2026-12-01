import React, { useEffect, useId, useRef, useState } from "react";
import { api, readView } from "./api.js";
import { ChessBoard, position } from "./board.jsx";
import { ExerciseLayout } from "./exercise_layout.jsx";
import { decodePuzzle, deliverPuzzleCommand, PuzzleBoard, recoverPuzzleActions, startPuzzle } from "./puzzle_play.jsx";

const themeNames = {
  mix: "Healthy mix", mateIn5: "Mate in 5 or more", attackingF2F7: "Attacking f2 or f7",
  xRayAttack: "X-ray attack", masterVsMaster: "Master vs. Master", superGM: "Super GM",
  morphysMate: "Morphy’s mate", pillsburysMate: "Pillsbury’s mate",
  vukovicMate: "Vuković mate", anastasiaMate: "Anastasia’s mate",
  bodenMate: "Boden’s mate", swallowstailMate: "Swallow’s tail mate",
};
function name(key) {
  const label = key.replace(/([a-z])([A-Z0-9])/g, "$1 $2").toLowerCase();
  return themeNames[key] ?? label[0].toUpperCase() + label.slice(1);
}
const band = (pack) => pack.ceiling === null ? `${pack.band}+` : `${pack.band}–${pack.ceiling}`;
const packsUrl = "tactics/packs";
const playsUrl = "tactics/plays";
const startingPosition = position({ moves: [] });
const maxActivationDecisions = 3;
const moveDecision = ({ dataset, play, step }) => JSON.stringify([dataset, play, step]);
const moveEnvelope = ({ dataset, play, step, played }) => JSON.stringify([dataset, play, step, played]);
const matchesPlay = (address, view) => address?.dataset === view.dataset && address.play === view.play &&
  (address.step === undefined || address.step === view.step);

const packSessionKey = "tempo.tactic-pack-session";

function savedPackSession() {
  try {
    return JSON.parse(sessionStorage.getItem(packSessionKey));
  } catch {
    return null;
  }
}

function savePackSession(session) {
  try {
    if (session) sessionStorage.setItem(packSessionKey, JSON.stringify(session));
    else sessionStorage.removeItem(packSessionKey);
  } catch {
    // The pack position aids navigation. Puzzle commands have their own journal.
  }
}

function rememberAcceptedStart(reply, { intent }) {
  const session = savedPackSession();
  if (session?.request === intent.request && session.dataset === intent.dataset &&
      session.revision === intent.revision) {
    savePackSession({ ...session, play: reply.play, request: null });
  }
}

function nextUnfinished(members, exclude = null) {
  const available = member => member.puzzle !== exclude && !member.done;
  return members?.find(member => available(member) && member.resume) ?? members?.find(available);
}

function restoredSelection(saved, catalog) {
  if (saved && catalog && saved.dataset === catalog.dataset && saved.revision === catalog.revision &&
      catalog.themes.some(({ key }) => key === saved.theme)) {
    return { theme: saved.theme, band: Number.isSafeInteger(saved.band) ? saved.band : null };
  }
  return null;
}

export function TacticPacks({ sounds, overlayOpen = false }) {
  const [index, setIndex] = useState(null);
  const [indexIssue, setIndexIssue] = useState(null);
  const [theme, setTheme] = useState("hangingPiece");
  const [packs, setPacks] = useState(null);
  const [restoredPack, setRestoredPack] = useState(null);
  const [morePacks, setMorePacks] = useState(false);
  const [selected, setSelected] = useState(null);
  const [members, setMembers] = useState(null);
  const [pendingPlays, setPendingPlays] = useState([]);
  const [view, setView] = useState(null);
  const [issue, setIssue] = useState("");
  const [activationIssue, setActivationIssue] = useState(null);
  const [recoveryIssue, setRecoveryIssue] = useState(null);
  const [recovering, setRecovering] = useState(false);
  const [checkingDecision, setCheckingDecision] = useState(null);
  const [pendingSuccessor, setPendingSuccessor] = useState(null);
  const [packsIssue, setPacksIssue] = useState("");
  const [membersIssue, setMembersIssue] = useState("");
  const [busy, setBusy] = useState(false);
  const running = useRef(false);
  const mounted = useRef(false);
  const recoveryRequest = useRef(null);
  const activationRequest = useRef(null);
  const deliveringMoves = useRef(new Map());
  const restoringSelection = useRef(false);
  const catalogBasis = useRef(null);
  const currentView = useRef(view);
  currentView.current = view;
  const retry = useRef(null);
  const [refresh, setRefresh] = useState(0);
  const [retryPacks, setRetryPacks] = useState(0);
  const [retryMembers, setRetryMembers] = useState(0);
  const panelPrefix = useId();
  const expandedHeader = useRef(null);
  const themePicker = useRef(null);
  const returnFocus = useRef(false);
  const playing = Boolean(view);
  const successorPending = view && pendingSuccessor?.dataset === view.dataset && pendingSuccessor.play === view.play;

  async function readIndex(signal) {
    const next = await readView(packsUrl, signal);
    if (index && (index.dataset !== next.dataset || index.revision !== next.revision)) {
      const session = savedPackSession();
      savePackSession(session?.dataset === next.dataset && (session.play || session.request)
        ? { ...session, band: null } : null);
      if (currentView.current && currentView.current.dataset !== next.dataset) setView(null);
      setSelected(null); setPacks(null); setRestoredPack(null); setMorePacks(false); setMembers(null);
    }
    catalogBasis.current = next;
    setIndex(next);
    return next;
  }
  async function resume(id, dataset, signal) {
    const reply = await readView(`${playsUrl}/${id}`, signal);
    const resumed = decodePuzzle(reply, "tactics", { dataset: reply?.dataset, play: id });
    if (dataset !== undefined && resumed.dataset !== dataset) {
      const error = new Error("This puzzle belongs to a different Tempo dataset.");
      error.code = "stale_dataset";
      throw error;
    }
    return resumed;
  }
  async function readPending(after = 0, signal) {
    const page = await api(`${playsUrl}?after=${after}`, undefined, signal);
    setPendingPlays((old) => after ? [...old, ...page] : page);
  }
  async function run(work) {
    if (running.current) return;
    running.current = true;
    retry.current = work;
    setBusy(true);
    setIssue("");
    try { await work(); retry.current = null; }
    catch (error) { if (mounted.current) setIssue(error.message); }
    finally { running.current = false; if (mounted.current) setBusy(false); }
  }
  function deliverRecovered(command, onAccepted) {
    if (command.kind !== "move") return deliverPuzzleCommand("tactics", command, onAccepted);
    const key = moveEnvelope(command.intent);
    const pending = deliveringMoves.current.get(key);
    if (pending) return pending;
    const delivery = deliverPuzzleCommand("tactics", command, onAccepted).finally(() => deliveringMoves.current.delete(key));
    deliveringMoves.current.set(key, delivery);
    return delivery;
  }
  async function restoreCatalog(saved, signal, retryOnce = false) {
    const selectedFirstPlay = Number.isSafeInteger(saved?.band) && Boolean(saved.play || saved.request) &&
      currentView.current?.mode !== "practice";
    let basis;
    try {
      basis = await readView(packsUrl, signal);
    } catch (error) {
      if (signal.aborted) return;
      if (selectedFirstPlay && retryOnce) {
        return restoreCatalog(saved, signal);
      } else {
        setIndexIssue({
          message: error.message,
          selectedFirstPlay,
          retry: () => restoreCatalog(savedPackSession(), signal),
        });
      }
      return;
    }
    if (signal.aborted) return;
    catalogBasis.current = basis;
    const selection = restoredSelection(savedPackSession(), basis);
    if (currentView.current && currentView.current.dataset !== basis.dataset) {
      currentView.current = null;
      setView(null);
    }
    setIndex(basis);
    setIndexIssue(null);
    if (selection) setTheme(selection.theme);
    setSelected(selection?.band ?? null);
  }
  useEffect(() => {
    mounted.current = true;
    const initialSession = savedPackSession();
    const catalogRequest = new AbortController();
    restoringSelection.current = Number.isSafeInteger(initialSession?.band);
    const initialCatalog = restoreCatalog(initialSession, catalogRequest.signal, true);

    async function recover(request, saved) {
      let recovered = null;
      let multiple = false;
      let recoveredStart = null;
      let restoredStart = false;
      let failure = null;
      let activationFailed = false;
      const moves = new Set();
      const attemptedMoves = new Map();
      const savedPlay = saved?.dataset && Number.isSafeInteger(saved.play) && saved.play > 0 ? saved : null;
      const start = typeof saved?.dataset === "string" && typeof saved.revision === "string" &&
        typeof saved.request === "string" && /^[a-f0-9-]{36}$/i.test(saved.request) ? saved : null;
      setPendingSuccessor(start);
      async function readPlay(address) {
        if (!address) return null;
        try { return await resume(address.play, address.dataset, request.signal); }
        catch (error) {
          if (!["stale_attempt", "stale_dataset"].includes(error.code)) throw error;
          return null;
        }
      }
      function showRecoveredPlay(play) {
        const basis = catalogBasis.current;
        const displayed = play && (!basis || basis.dataset === play.dataset) ? play : null;
        if (!request.signal.aborted) {
          currentView.current = displayed;
          setView(displayed);
        }
        return displayed;
      }
      function deliverThisPass(command, onAccepted) {
        if (command.kind !== "move") return deliverRecovered(command, onAccepted);
        const key = moveEnvelope(command.intent);
        const attempted = attemptedMoves.get(key);
        if (attempted) return attempted;
        const delivery = deliverRecovered(command, onAccepted);
        attemptedMoves.set(key, delivery);
        return delivery;
      }
      async function activateRecovered(play) {
        if (request.signal.aborted) return;
        const basis = catalogBasis.current;
        if (!play || (basis && basis.dataset !== play.dataset)) return showRecoveredPlay(null);
        try {
          await activatePuzzle(play, { signal: request.signal, publish: showRecoveredPlay, deliverCommand: deliverThisPass });
          return currentView.current;
        } catch (error) {
          failure ??= error;
          activationFailed = true;
          const address = { dataset: play.dataset, play: play.play };
          const displayed = currentView.current;
          if (displayed && matchesPlay(address, displayed) && !displayed.result) moves.add(moveDecision(displayed));
          return currentView.current;
        }
      }
      const active = await readPlay(savedPlay);
      if (request.signal.aborted) return;
      if (savedPlay) {
        const displayed = await activateRecovered(active);
        if (activationFailed) { publishRecovery(); return; }
        if (!request.signal.aborted && !displayed && !saved.request) {
          savePackSession(Number.isSafeInteger(saved.band) ? { ...saved, play: null } : null);
        }
      }
      function publishRecovery() {
        if (request.signal.aborted) return;
        setRecoveryIssue(failure && { message: failure.message, moves: new Set(moves), retry: startRecovery });
      }
      const onAccepted = (reply, command) => {
        const basis = catalogBasis.current;
        if (request.signal.aborted || (basis && basis.dataset !== reply.dataset)) return;
        if (command.kind === "start" && command.intent.request === saved?.request &&
            command.intent.dataset === saved.dataset && command.intent.revision === saved.revision) {
          rememberAcceptedStart(reply, command);
          recoveredStart = reply;
        }
        multiple ||= Boolean(recovered && (recovered.play !== reply.play || recovered.dataset !== reply.dataset));
        recovered = reply;
      };
      try {
        await recoverPuzzleActions("tactics", {
          start, onAccepted, signal: request.signal, scanRemaining: true, deliverCommand: deliverThisPass,
          onFailure: (error, command) => {
            failure ??= error;
            if (command?.kind === "move") moves.add(moveDecision(command.intent));
          },
          onStartChecked: async settled => {
            if (recoveredStart) {
              await activateRecovered(await readPlay(recoveredStart));
              restoredStart = true;
            }
            if (!request.signal.aborted && settled) setPendingSuccessor(null);
            if (activationFailed) throw failure;
            publishRecovery();
          },
        });
      } catch (error) {
        failure ??= error;
      }
      if (request.signal.aborted) return;
      publishRecovery();

      const preserveSession = Boolean(failure && saved?.request && !recoveredStart);
      const nextAddress = restoredStart ? null : recoveredStart ?? (!saved && !multiple ? recovered : null);
      if (nextAddress) {
        await activateRecovered(await readPlay(nextAddress));
        publishRecovery();
      }
      await initialCatalog;
      if (request.signal.aborted || preserveSession) return;
      const resumed = currentView.current;
      const basis = catalogBasis.current;
      if (basis) {
        const selection = restoredSelection(saved, basis);
        savePackSession((selection?.band != null || resumed) ? {
          dataset: basis.dataset, revision: basis.revision, theme: selection?.theme ?? theme,
          band: selection?.band ?? null, play: resumed?.play ?? null,
        } : null);
      } else if (resumed) {
        savePackSession({ dataset: resumed.dataset, revision: saved?.revision ?? null, theme: saved?.theme ?? theme,
          band: saved?.band ?? null, play: resumed.play });
      }
    }

    async function startRecovery() {
      if (recoveryRequest.current || !mounted.current) return;
      const request = new AbortController();
      const saved = savedPackSession();
      recoveryRequest.current = request;
      setRecovering(true);
      try { await recover(request, saved); }
      catch (error) {
        if (!request.signal.aborted) {
          const unavailable = saved?.play ? { dataset: saved.dataset, play: saved.play } : null;
          setRecoveryIssue(previous => ({ ...previous, message: error.message, unavailable, retry: startRecovery }));
          setCheckingDecision(null);
        }
      } finally {
        recoveryRequest.current = null;
        if (mounted.current) setRecovering(false);
      }
    }
    void startRecovery();
    return () => {
      mounted.current = false;
      catalogRequest.abort();
      recoveryRequest.current?.abort();
      activationRequest.current?.abort();
    };
  }, []);
  useEffect(() => {
    if (!index?.revision || playing || !index.themes.some(({ key }) => key === theme)) return;
    const request = new AbortController();
    setPacksIssue("");
    async function load() {
      const next = await api(`${packsUrl}/${encodeURIComponent(theme)}`, undefined, request.signal);
      if (next.revision !== index.revision) { await readIndex(request.signal); return; }
      const last = next.packs.at(-1)?.band;
      setPacks((old) => [...next.packs, ...(old ?? []).filter((pack) => pack.band > last)]);
      if (!packs || packs.length <= 50) setMorePacks(next.packs.length === 50);
      // A restored selection can sit outside the contiguous pages. Keep the
      // addressed row separate so More packs still visits every intervening band.
      if (selected !== null && next.packs.length === 50 && selected > last &&
          !packs?.some(pack => pack.band === selected)) {
        const addressed = await api(`${packsUrl}/${encodeURIComponent(theme)}?after=${selected - 1}`,
          undefined, request.signal);
        if (addressed.revision !== index.revision) { await readIndex(request.signal); return; }
        setRestoredPack(addressed.packs.find(pack => pack.band === selected) ?? null);
      }
      await readPending(0, request.signal);
    }
    load().catch((error) => {
      if (!request.signal.aborted) setPacksIssue(error.message);
    });
    return () => request.abort();
  }, [index, theme, refresh, retryPacks, playing]);
  useEffect(() => {
    if (selected === null || (playing && members) || !index?.revision) return;
    const request = new AbortController();
    setMembersIssue("");
    async function load() {
      const reply = await readView(`${packsUrl}/${encodeURIComponent(theme)}/${selected}`, request.signal);
      if (reply.revision !== index.revision) { await readIndex(request.signal); return; }
      const current = currentView.current;
      if (current && !reply.puzzles.some(member => member.puzzle === current.puzzle)) {
        setSelected(null);
        remember(current.play, null);
        return;
      }
      setMembers(reply.puzzles);
    }
    load().catch((error) => {
      if (!request.signal.aborted) setMembersIssue(error.message);
    });
    return () => request.abort();
  }, [selected, theme, index, refresh, retryMembers, playing]);
  useEffect(() => {
    if (playing || !returnFocus.current || (selected !== null && !expandedHeader.current && !packsIssue)) return;
    returnFocus.current = false;
    (expandedHeader.current ?? themePicker.current)?.focus();
  }, [playing, selected, packs, restoredPack, packsIssue]);
  function remember(play, selectedBand = selected, request = null) {
    savePackSession(index?.revision ? {
      dataset: index.dataset, revision: index.revision, theme, band: selectedBand, play, request,
    } : null);
  }
  function cancelRecovery() {
    recoveryRequest.current?.abort();
    activationRequest.current?.abort();
    setCheckingDecision(null);
    setPendingSuccessor(null);
    setActivationIssue(null);
  }
  function selectBand(band) {
    setSelected(band);
    setMembers(null);
    setMembersIssue("");
  }
  function choose(band) {
    cancelRecovery();
    remember(null, band);
    selectBand(band);
    setIssue("");
  }
  function showView(next, selectedBand = selected) {
    if (currentView.current?.dataset !== next.dataset || currentView.current.play !== next.play) {
      remember(next.play, selectedBand);
    }
    currentView.current = next;
    setView(next);
    if (next.mode !== "first" || !next.result) return;
    if (members?.some((item) => item.puzzle === next.puzzle && !item.done)) {
      setPacks((old) => old?.map((pack) => pack.band === selected ? { ...pack, done: pack.done + 1 } : pack));
    }
    setMembers((old) => old && old.map((item) => item.puzzle === next.puzzle ? { ...item, done: true, resume: false } : item));
    setPendingPlays((old) => old.filter((item) => item.play !== next.play));
  }
  async function activatePuzzle(view, {
    selectedBand = selected, signal, publish = showView, deliverCommand = deliverRecovered,
  }) {
    const ownsActivation = () => !signal.aborted && mounted.current &&
      (!catalogBasis.current || catalogBasis.current.dataset === view.dataset);
    if (!ownsActivation()) return;
    let active = view;
    for (let checked = 0; checked < maxActivationDecisions; checked += 1) {
      const decision = moveDecision(active);
      setCheckingDecision(active.result ? null : decision);
      publish(active, selectedBand);
      let failure;
      let refreshed;
      if (!active.result) {
        await recoverPuzzleActions("tactics", {
          active, signal, deliverCommand,
          onFailure: (error, command) => { if (command) failure ??= error; },
          onActiveChecked: async settled => {
            if (settled && ownsActivation()) refreshed = await resume(active.play, active.dataset, signal);
          },
        });
      }
      if (!ownsActivation()) return;
      if (failure) throw failure;
      const checkedView = active;
      setRecoveryIssue(issue => {
        const matchedRead = issue && matchesPlay(issue.unavailable, checkedView);
        if (!matchedRead && !issue?.moves?.has(decision)) return issue;
        const moves = new Set(issue.moves);
        moves.delete(decision);
        const unavailable = matchedRead ? null : issue.unavailable;
        return unavailable || moves.size ? { ...issue, unavailable, moves } : null;
      });
      if (refreshed && !refreshed.result && moveDecision(refreshed) !== decision) {
        active = refreshed;
        continue;
      }
      if (refreshed) publish(refreshed, selectedBand);
      setCheckingDecision(null);
      return;
    }
    setCheckingDecision(moveDecision(active));
    publish(active, selectedBand);
    throw new Error("The puzzle kept changing while its saved moves were recovering. Retry.");
  }
  async function startActivation(address, { issued, checkMembership = false } = {}) {
    cancelRecovery();
    setIssue("");
    const request = new AbortController();
    const ownsAddress = () => !request.signal.aborted && mounted.current &&
      (!catalogBasis.current || catalogBasis.current.dataset === address.dataset);
    activationRequest.current = request;
    const displayed = currentView.current;
    if (displayed && matchesPlay(address, displayed) && !displayed.result) {
      setCheckingDecision(moveDecision(displayed));
    }
    try {
      const next = issued ?? await resume(address.play, address.dataset, request.signal);
      if (!ownsAddress()) return;
      const belongs = !checkMembership || !members || members.some(member => member.puzzle === next.puzzle);
      if (!belongs) selectBand(null);
      await activatePuzzle(next, { signal: request.signal, selectedBand: belongs ? selected : null });
    } catch (error) {
      if (ownsAddress()) {
        setActivationIssue({ message: error.message, retry: () => startActivation(address, { checkMembership }) });
      }
    } finally {
      if (activationRequest.current === request) activationRequest.current = null;
    }
  }
  function refreshPuzzle(view) {
    const address = { dataset: view.dataset, play: view.play };
    const displayed = currentView.current;
    if (displayed && matchesPlay(address, displayed)) return startActivation(address);
  }
  async function loadMorePacks() {
    cancelRecovery();
    const next = await api(`${packsUrl}/${encodeURIComponent(theme)}?after=${packs.at(-1).band}`);
    if (next.revision !== index.revision) { await readIndex(); return; }
    setPacks((old) => [...old, ...next.packs]);
    setMorePacks(next.packs.length === 50);
  }
  function tryPuzzle(member) {
    if (successorPending) return;
    cancelRecovery();
    const intent = { puzzle: member.puzzle, practice: member.done, request: crypto.randomUUID(),
      dataset: index.dataset, revision: index.revision };
    void run(async () => {
      remember(view?.play ?? null, selected, intent.request);
      const reply = await startPuzzle(intent, rememberAcceptedStart);
      if (!mounted.current) return;
      if (reply) {
        void startActivation({ dataset: reply.dataset, play: reply.play }, { issued: reply });
      } else {
        remember(null);
        setView(null);
        async function refreshPacks() {
          await readIndex();
          if (mounted.current) setRefresh((value) => value + 1);
        }
        retry.current = refreshPacks;
        await refreshPacks();
      }
    });
  }
  const nextMember = nextUnfinished(members);
  const following = nextUnfinished(members, view?.puzzle);
  const visiblePacks = restoredPack && packs && !packs.some(pack => pack.band === restoredPack.band)
    ? [...packs, restoredPack] : packs;
  const recommended = packs?.find((pack) => pack.done < 20);
  const selectedPack = visiblePacks?.find((pack) => pack.band === selected);
  const nextPack = selectedPack && packs?.find((pack) => pack.band > selected && pack.done < 20);
  function returnToPacks() {
    cancelRecovery();
    remember(null);
    returnFocus.current = true;
    currentView.current = null;
    setView(null);
    setRefresh((value) => value + 1);
  }
  function openNextPack() {
    returnToPacks();
    choose(nextPack.band);
  }
  function continueSolved() {
    if (running.current || successorPending || currentView.current !== view) return;
    if (view.mode === "first" && following) tryPuzzle(following);
    else returnToPacks();
  }
  const awaitingSelectedPack = view?.mode === "first" &&
    (indexIssue?.selectedFirstPlay || (!index && restoringSelection.current) || (selected !== null && !members));
  const indexRecovery = indexIssue && <p role="alert">{indexIssue.message} <button disabled={busy}
    onClick={() => run(indexIssue.retry)}>Retry</button></p>;
  const commandRecovery = recoveryIssue && <p role="alert">{recoveryIssue.message} <button disabled={recovering || busy}
    onClick={() => void recoveryIssue.retry()}>Retry</button></p>;
  const playRecovery = activationIssue && <p role="alert">{activationIssue.message}{" "}
    <button onClick={() => void activationIssue.retry()}>Retry</button></p>;
  const displayedDecision = view && moveDecision(view);
  const savedReadUncertain = view && matchesPlay(recoveryIssue?.unavailable, view);
  const blocked = view && (checkingDecision === displayedDecision || savedReadUncertain ||
    recoveryIssue?.moves?.has(displayedDecision));
  const nextPackButton = nextPack && <button disabled={busy} onClick={openNextPack}>Open next pack {band(nextPack)}</button>;
  if (view) return <PuzzleBoard key={view.play} view={view} scope="tactics" sounds={sounds} onView={showView}
    onRefresh={() => refreshPuzzle(view)}
    onSolved={!busy && !issue && !activationIssue && !blocked && !successorPending && !awaitingSelectedPack ? continueSolved : undefined}
    blocked={blocked}
    holdContinuation={overlayOpen}
    heading={<>
      <button disabled={busy} onClick={returnToPacks}>{selected !== null ? "Back to pack" : "Back to packs"}</button>
      <h2>Lichess puzzle</h2>
    </>}
    continuation={view.result?.rating === "Again" && view.mode === "first" && members && (following
      ? <button disabled={busy || successorPending} onClick={() => tryPuzzle(following)}>Next puzzle</button>
      : nextPackButton)}>
    {indexRecovery}
    {commandRecovery}
    {playRecovery}
    {awaitingSelectedPack && membersIssue && <p role="alert">{membersIssue} <button disabled={busy}
      onClick={() => setRetryMembers((value) => value + 1)}>Retry</button></p>}
    {issue && <p role="alert">{issue} <button disabled={busy} onClick={() => run(retry.current)}>Retry</button></p>}
  </PuzzleBoard>;
  return <ExerciseLayout label="Puzzle packs"
    board={<ChessBoard game={startingPosition} orientation="white" identity="tactics-pack-browser" />}>
    {issue && <p role="alert">{issue} <button disabled={busy} onClick={() => run(retry.current)}>Retry</button></p>}
    {indexRecovery}
    {commandRecovery}
    {playRecovery}
    {!index && !issue && !indexIssue && <p role="status">Loading puzzle packs…</p>}
    {index?.revision === null && <p>Puzzle packs have not been imported.</p>}
    {index?.revision && <>
      <div className="pack-theme">
        <label htmlFor={`${panelPrefix}-theme`}>Theme</label>
        <select id={`${panelPrefix}-theme`} ref={themePicker} value={theme} disabled={busy} onChange={(event) => {
          setTheme(event.target.value);
          choose(null);
          savePackSession(null);
          setPacks(null);
          setRestoredPack(null);
          setMorePacks(false);
          setPacksIssue("");
        }}>
          {index.themes.map(({ key }) => <option key={key} value={key}>{name(key)}</option>)}
        </select>
      </div>
      {pendingPlays.length > 0 && <details className="pack-progress">
        <summary>In progress</summary>
        <ul className="items">{pendingPlays.map((item) => <li key={item.play}>
          <button disabled={busy} onClick={() => void startActivation({ dataset: index.dataset, play: item.play }, { checkMembership: true })}
          >Resume {item.puzzle}</button>
        </li>)}</ul>
        {pendingPlays.length % 50 === 0 && <button disabled={busy} onClick={() => run(() => readPending(pendingPlays.at(-1).play))}>More in-progress puzzles</button>}
      </details>}
      {packsIssue && <p role="alert">{packsIssue} <button disabled={busy} onClick={() => setRetryPacks((value) => value + 1)}>Retry</button></p>}
      {!packs && !packsIssue && <p role="status">Loading rating bands…</p>}
      <div className="pack-accordion">{visiblePacks?.map((pack) => {
        const expanded = pack.band === selected;
        const panelId = `${panelPrefix}-${pack.band}`;
        return <div key={pack.band} className="pack-band">
          <h2><button className="pack-header" aria-expanded={expanded} aria-controls={panelId}
            ref={expanded ? expandedHeader : null} disabled={busy}
            onClick={() => choose(expanded ? null : pack.band)}>
            <span>{band(pack)}{pack === recommended && <small>Recommended</small>}</span>
            <small>{pack.done}/20</small>
          </button></h2>
          <div id={panelId} className="pack-body" hidden={!expanded}>{expanded && <>
            {membersIssue && <p role="alert">{membersIssue} <button disabled={busy} onClick={() => setRetryMembers((value) => value + 1)}>Retry</button></p>}
            {!members && !membersIssue && <p role="status">Loading puzzles…</p>}
            {members && <>
              {nextMember
                ? <button className="primary" disabled={busy} onClick={() => tryPuzzle(nextMember)}>{nextMember.resume ? "Resume puzzle" : "Play next puzzle"}</button>
                : nextPackButton}
              <ul className="items">{members.map((member, offset) => <li key={member.puzzle}>
                <button disabled={busy || (!member.done && member.puzzle !== nextMember?.puzzle)}
                  onClick={() => tryPuzzle(member)}>
                  Puzzle {offset + 1} <small>{member.rating}{member.done ? " · Practice" : ""}</small>
                </button>
              </li>)}</ul>
            </>}
          </>}</div>
        </div>;
      })}</div>
      {morePacks && <button disabled={busy} onClick={() => run(loadMorePacks)}>More packs</button>}
    </>}
  </ExerciseLayout>;
}
