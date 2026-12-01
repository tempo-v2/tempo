import React, { useEffect, useId, useRef, useState } from "react";
import { readView } from "./api.js";
import { ChessBoard, position } from "./board.jsx";
import { ExerciseLayout } from "./exercise_layout.jsx";
import { hasPendingPuzzleCommand } from "./puzzle-journal.js";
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

function pendingStart(session) {
  return typeof session?.dataset === "string" && typeof session.revision === "string" &&
    typeof session.request === "string" && /^[a-f0-9-]{36}$/i.test(session.request) ? session : null;
}

// Durable deliveries outlive a Pack mount. A returning view can join an exact
// receipt, while each lane keeps its slot until the underlying delivery settles.
const recoveryLanes = { selected: null, unrelated: null };
const packDeliveries = new Map();
const packSettlementObservers = new Map();
let packDeliveryRevision = 0;

const packPlayKey = (dataset, play) => JSON.stringify(["play", dataset, play]);

function observePackSettlement(key, signal) {
  const observers = packSettlementObservers.get(key) ?? new Set();
  const observation = { step: -1, close };
  function close() {
    signal?.removeEventListener("abort", close);
    observers.delete(observation);
    if (!observers.size && packSettlementObservers.get(key) === observers) packSettlementObservers.delete(key);
  }
  if (!signal?.aborted) {
    observers.add(observation);
    packSettlementObservers.set(key, observers);
    signal?.addEventListener("abort", close, { once: true });
  }
  return observation;
}

function notePackSettlement(key, step) {
  for (const observer of packSettlementObservers.get(key) ?? []) {
    observer.step = Math.max(observer.step, step);
  }
}

function packMoveDeliveries(dataset, play) {
  return [...packDeliveries.values()].filter(({ command }) =>
    command.kind === "move" && command.intent.dataset === dataset && command.intent.play === play);
}

function observePackDelivery(record, command, onAccepted, signal) {
  if (!onAccepted || record.listeners.has(onAccepted)) return;
  if (record.reply) {
    onAccepted(record.reply, command);
    return;
  }
  function detach() {
    signal.removeEventListener("abort", detach);
    record.listeners.delete(onAccepted);
  }
  record.listeners.set(onAccepted, detach);
  signal.addEventListener("abort", detach, { once: true });
}

async function deliverPackRecovery(lane, command, onAccepted, signal, authorized) {
  const { dataset, play, step, played, request } = command.intent;
  const key = command.kind === "start"
    ? JSON.stringify([dataset, "start", request]) : JSON.stringify([dataset, "move", play, step, played]);
  let journalPending;
  let checkedRevision;
  while (!signal.aborted && authorized()) {
    const exact = packDeliveries.get(key);
    if (exact) {
      observePackDelivery(exact, command, onAccepted, signal);
      return exact.delivery;
    }
    if (journalPending === false) return null;
    const busy = recoveryLanes[lane];
    if (busy) {
      await busy.catch(() => {});
      journalPending = undefined;
      continue;
    }
    // Context and slot waits can outlive the journal entry. Check the exact
    // key before a fresh POST, then revisit the live deliveries after the read.
    if (journalPending === undefined || checkedRevision !== packDeliveryRevision) {
      checkedRevision = packDeliveryRevision;
      journalPending = await hasPendingPuzzleCommand("tactics", command);
      continue;
    }
    const record = { command, reply: null, settled: false, listeners: new Map() };
    packDeliveryRevision += 1;
    observePackDelivery(record, command, onAccepted, signal);
    const delivery = deliverPuzzleCommand("tactics", command, reply => {
      record.reply = reply;
      if (command.kind === "start") rememberAcceptedStart(reply, command);
      for (const accepted of record.listeners.keys()) accepted(reply, command);
    }).then(reply => {
      record.settled = true;
      if (command.kind === "move") notePackSettlement(packPlayKey(dataset, play), step);
      return reply;
    }).finally(() => {
      for (const detach of record.listeners.values()) detach();
      packDeliveries.delete(key);
      recoveryLanes[lane] = null;
    });
    record.delivery = delivery;
    packDeliveries.set(key, record);
    recoveryLanes[lane] = delivery;
    return delivery;
  }
}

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
    savePackSession({ ...session, play: reply.play, request: null, acceptedRequest: intent.request });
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
  const [recoveryIssue, setRecoveryIssue] = useState(null);
  const [playIssue, setPlayIssue] = useState(null);
  const [startIssue, setStartIssue] = useState(null);
  const [recovering, setRecovering] = useState(false);
  const [checkingDecision, setCheckingDecision] = useState(null);
  const [pendingSuccessor, setPendingSuccessor] = useState(() => pendingStart(savedPackSession()));
  const [packsIssue, setPacksIssue] = useState("");
  const [membersIssue, setMembersIssue] = useState("");
  const [busy, setBusy] = useState(false);
  const running = useRef(false);
  const mounted = useRef(false);
  const recoveryRequest = useRef(null);
  const playRequest = useRef(null);
  const startRequest = useRef(null);
  const restoreAddressedPlay = useRef(null);
  const foregroundDelivery = useRef(null);
  const presentationRevision = useRef(0);
  const restoringSelection = useRef(false);
  const catalogBasis = useRef(null);
  const contextDataset = useRef(null);
  const manualReads = useRef(null);
  const catalogRetry = useRef(null);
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
  const packStartPending = !view && index && pendingSuccessor?.dataset === index.dataset &&
    pendingSuccessor.revision === index.revision && pendingSuccessor.theme === theme && pendingSuccessor.band === selected;

  async function readIndex(signal = manualReads.current?.signal) {
    const next = await readView(packsUrl, signal);
    if (index && (index.dataset !== next.dataset || index.revision !== next.revision)) {
      const session = savedPackSession();
      savePackSession(session?.dataset === next.dataset && (session.play || session.request)
        ? { ...session, band: null } : null);
      setSelected(null); setPacks(null); setRestoredPack(null); setMorePacks(false); setMembers(null);
    }
    catalogBasis.current = next;
    setIndex(next);
    return next;
  }
  async function resume(id, dataset, signal = manualReads.current?.signal) {
    const observation = observePackSettlement(packPlayKey(dataset, id), signal);
    try {
      const reply = await readView(`${playsUrl}/${id}`, signal);
      const resumed = decodePuzzle(reply, "tactics", { dataset: reply?.dataset, play: id });
      if (dataset !== undefined && resumed.dataset !== dataset) {
        const error = new Error("This puzzle belongs to a different Tempo dataset.");
        error.code = "stale_dataset";
        throw error;
      }
      return { view: resumed, deliveries: packMoveDeliveries(dataset, id), settledStep: observation.step };
    } finally {
      observation.close();
    }
  }
  async function readPending(after = 0, signal = manualReads.current?.signal) {
    const page = await readView(`${playsUrl}?after=${after}`, signal);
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
  async function restoreCatalog(saved, signal, retryOnce = false) {
    catalogRetry.current = null;
    let basis;
    try {
      basis = await readView(packsUrl, signal);
      if (contextDataset.current && basis.dataset !== contextDataset.current) {
        if (retryOnce) return restoreCatalog(saved, signal);
        throw new Error("Tempo changed datasets while loading puzzle packs. Retry.");
      }
    } catch (error) {
      if (signal.aborted) return;
      const selectedFirstPlay = Number.isSafeInteger(saved?.band) && Boolean(saved.play || saved.request) &&
        currentView.current?.mode !== "practice";
      if (selectedFirstPlay && retryOnce) {
        if (currentView.current?.mode === "first") return restoreCatalog(saved, signal);
        if (!currentView.current) catalogRetry.current = { saved, signal };
      }
      setIndexIssue({
        message: error.message,
        selectedFirstPlay,
        retry: () => restoreCatalog(savedPackSession(), signal),
      });
      return;
    }
    if (signal.aborted) return;
    catalogBasis.current = basis;
    const selection = restoredSelection(savedPackSession(), basis);
    setIndex(basis);
    setIndexIssue(null);
    if (selection) setTheme(selection.theme);
    setSelected(selection?.band ?? null);
  }
  useEffect(() => {
    mounted.current = true;
    const initialSession = savedPackSession();
    const catalogRequest = new AbortController();
    manualReads.current = catalogRequest;
    const contextRequest = new AbortController();
    restoringSelection.current = Number.isSafeInteger(initialSession?.band);
    void restoreCatalog(initialSession, catalogRequest.signal, true);

    let contextRead;
    function readContext() {
      if (contextRead) return contextRead;
      contextRead = readView("context", contextRequest.signal).then(({ dataset }) => {
        if (typeof dataset !== "string" || !dataset) throw new Error("Tempo could not identify its current dataset. Retry.");
        contextDataset.current = dataset;
        if (currentView.current && currentView.current.dataset !== dataset) showRecoveredPlay(null, contextRequest.signal);
        if (catalogBasis.current && catalogBasis.current.dataset !== dataset) {
          catalogBasis.current = null;
          setIndex(null); setSelected(null); setPacks(null); setRestoredPack(null); setMorePacks(false); setMembers(null);
          void restoreCatalog(savedPackSession(), catalogRequest.signal);
        }
        return dataset;
      }).finally(() => { contextRead = null; });
      return contextRead;
    }
    async function readPlay(address, signal) {
      try { return await resume(address.play, address.dataset, signal); }
      catch (error) {
        if (!["stale_attempt", "stale_dataset"].includes(error.code)) throw error;
        return { view: null, deliveries: [] };
      }
    }
    function showRecoveredPlay(play, signal) {
      if (signal.aborted) return null;
      const dataset = contextDataset.current;
      const displayed = play && (!dataset || dataset === play.dataset) ? play : null;
      currentView.current = displayed;
      setView(displayed);
      const followup = catalogRetry.current;
      if (displayed && followup?.saved.dataset === displayed.dataset &&
          (!followup.saved.play || followup.saved.play === displayed.play)) {
        catalogRetry.current = null;
        if (displayed.mode === "first") void restoreCatalog(followup.saved, followup.signal);
      }
      return displayed;
    }
    async function deliverAuthorized(lane, command, onAccepted, signal) {
      const authorized = () => contextDataset.current === command.intent.dataset;
      try { return await deliverPackRecovery(lane, command, onAccepted, signal, authorized); }
      catch (error) {
        if (error.code === "stale_dataset") contextDataset.current = null;
        throw error;
      }
    }
    async function deliverAddressed(command, onAccepted, signal, foreground = false) {
      const dataset = contextDataset.current ?? await readContext();
      if (signal.aborted) return null;
      if (dataset !== command.intent.dataset) {
        if (foreground) throw new Error("This puzzle belongs to a different Tempo dataset.");
        return null;
      }
      const reply = await deliverAuthorized("selected", command, onAccepted, signal);
      if (!reply && foreground && !signal.aborted && contextDataset.current !== dataset) {
        throw new Error("This puzzle belongs to a different Tempo dataset.");
      }
      return reply;
    }
    foregroundDelivery.current = command => deliverAddressed(command, undefined, contextRequest.signal, true);
    function discardUnavailablePlay(address) {
      const session = savedPackSession();
      if (session?.dataset === address.dataset && session.play === address.play && !session.request) {
        savePackSession(Number.isSafeInteger(session.band) ? { ...session, play: null } : null);
      }
    }

    function changedDuringRead({ view, deliveries, settledStep }) {
      return view && (settledStep >= view.step || deliveries.some(({ command, reply, settled }) =>
        (reply || settled) && command.intent.step >= view.step));
    }

    let claimedPlay;
    async function restorePlay(address, pending = null, onResumed, hydrated) {
      if (!address || !mounted.current) return;
      playRequest.current?.abort();
      const request = new AbortController();
      playRequest.current = request;
      const { signal } = request;
      let finishRead;
      const claim = { dataset: address.dataset, play: address.play, step: undefined,
        ready: new Promise(resolve => { finishRead = resolve; }) };
      claimedPlay = claim;
      let decision = pending ? moveDecision(pending) : null;
      const previous = currentView.current;
      if (previous && previous.dataset === address.dataset && previous.play === address.play) {
        decision = moveDecision(previous);
        setCheckingDecision(decision);
      }
      setPlayIssue(null);
      try {
        if (hydrated?.verifyStart) {
          const issued = showRecoveredPlay(hydrated.view, signal);
          if (issued) {
            decision = moveDecision(issued);
            setCheckingDecision(decision);
          }
        }
        let read = hydrated?.verifyStart || !hydrated ? await readPlay(address, signal) : hydrated;
        for (let checked = 0; !signal.aborted; checked += 1) {
          const active = showRecoveredPlay(read.view, signal);
          claim.step = pending?.step ?? (active && !active.result ? active.step : null);
          finishRead();
          onResumed?.();
          onResumed = undefined;
          if (!active) {
            discardUnavailablePlay(address);
            return;
          }
          if (active.result && !pending) return;
          pending ??= active;
          decision = moveDecision(active);
          setCheckingDecision(decision);
          if (checked === maxActivationDecisions) {
            throw new Error("The puzzle kept changing while its saved moves were recovering. Retry.");
          }
          let failure;
          const settled = await recoverPuzzleActions("tactics", {
            dataset: active.dataset, active: pending, signal,
            deliverCommand: (command, onAccepted) => deliverAddressed(command, onAccepted, signal),
            onFailure: error => { failure ??= error; },
          });
          if (signal.aborted) return;
          if (failure) throw failure;
          const refresh = settled || changedDuringRead(read);
          const checkedDecision = moveDecision(pending);
          pending = null;
          if (!refresh) {
            if (checkedDecision !== decision) continue;
            return;
          }
          read = await readPlay(active, signal);
          if (read.view && !read.view.result &&
              (moveDecision(read.view) !== decision || changedDuringRead(read))) continue;
          const displayed = showRecoveredPlay(read.view, signal);
          if (!displayed && !signal.aborted) discardUnavailablePlay(address);
          return;
        }
      } catch (error) {
        if (!signal.aborted) setPlayIssue({ message: error.message, decision, retry: () => restorePlay(address, pending, onResumed) });
      } finally {
        if (signal.aborted && claim.step === undefined) claim.step = null;
        finishRead();
        if (playRequest.current === request) {
          playRequest.current = null;
          setCheckingDecision(null);
        }
      }
    }

    restoreAddressedPlay.current = restorePlay;

    async function restoreStart(saved) {
      const start = pendingStart(saved);
      if (!start || !mounted.current || startRequest.current) return;
      const request = new AbortController();
      startRequest.current = request;
      const { signal } = request;
      let accepted;
      let failure;
      setStartIssue(null);
      try {
        const dataset = contextDataset.current ?? await readContext();
        if (signal.aborted) return;
        if (dataset !== start.dataset) {
          setPendingSuccessor(null);
          return;
        }
        const settled = await recoverPuzzleActions("tactics", {
          dataset, start, signal,
          onAccepted: reply => { accepted = reply; },
          onFailure: error => { failure ??= error; },
          deliverCommand: (command, onAccepted) => deliverAddressed(command, onAccepted, signal),
        });
        if (signal.aborted) return;
        if (failure) throw failure;
        if (!accepted && settled) {
          const session = savedPackSession();
          if (session?.dataset === start.dataset && session.revision === start.revision) {
            if (session.acceptedRequest === start.request && Number.isSafeInteger(session.play) && session.play > 0) {
              accepted = session;
            } else if (session.request === start.request) {
              savePackSession({ ...session, request: null });
            }
          }
        }
        if (accepted) void restorePlay(accepted, null, () => setPendingSuccessor(null));
        else if (settled) setPendingSuccessor(null);
      } catch (error) {
        if (!signal.aborted) setStartIssue({ message: error.message, retry: () => restoreStart(start) });
      } finally {
        if (startRequest.current === request) startRequest.current = null;
      }
    }

    async function recover(request) {
      const revision = presentationRevision.current;
      const canPresent = () => !request.signal.aborted && presentationRevision.current === revision;
      const saved = savedPackSession();
      const dataset = await readContext();
      if (request.signal.aborted) return;
      let recovered = null;
      let multiple = false;
      let failure = null;
      let deferred;
      function skip({ kind, intent }) {
        if (kind === "start") return intent.dataset === saved?.dataset && intent.request === saved.request;
        if (intent.dataset !== claimedPlay?.dataset || intent.play !== claimedPlay.play) return false;
        if (claimedPlay.step === undefined) deferred = claimedPlay;
        return claimedPlay.step === undefined || (claimedPlay.step !== null && intent.step >= claimedPlay.step);
      }
      const recovery = {
        dataset, skip, signal: request.signal,
        onAccepted: reply => {
          if (!canPresent()) return;
          multiple ||= Boolean(recovered && recovered.play !== reply.play);
          recovered = reply;
        },
        onFailure: error => { failure ??= error; },
        deliverCommand: (command, onAccepted) => deliverAuthorized("unrelated", command, onAccepted, request.signal),
      };
      await recoverPuzzleActions("tactics", recovery);
      // Other plays do not wait for the addressed read. When its step becomes
      // known, a second indexed pass can settle deferred earlier receipts.
      if (deferred && !request.signal.aborted) {
        await deferred.ready;
        if (!request.signal.aborted && deferred.step !== undefined) {
          await recoverPuzzleActions("tactics", { ...recovery, play: deferred.play });
        }
      }
      if (canPresent() && !saved && !multiple && recovered) {
        const basis = catalogBasis.current;
        savePackSession({
          dataset, revision: basis?.dataset === dataset ? basis.revision : null, theme, band: null, play: recovered.play,
        });
        void restorePlay(recovered);
      }
      if (failure) throw failure;
    }

    async function startRecovery() {
      if (recoveryRequest.current || !mounted.current) return;
      const request = new AbortController();
      recoveryRequest.current = request;
      setRecovering(true);
      try {
        await recover(request);
        if (!request.signal.aborted) setRecoveryIssue(null);
      } catch (error) {
        if (!request.signal.aborted) setRecoveryIssue({ message: error.message, retry: startRecovery });
      } finally {
        recoveryRequest.current = null;
        if (mounted.current) setRecovering(false);
      }
    }
    if (initialSession?.dataset && Number.isSafeInteger(initialSession.play) && initialSession.play > 0) {
      void restorePlay(initialSession);
    }
    void startRecovery();
    void restoreStart(initialSession);
    return () => {
      mounted.current = false;
      catalogRequest.abort();
      contextRequest.abort();
      startRequest.current?.abort();
      playRequest.current?.abort();
      restoreAddressedPlay.current = null;
      foregroundDelivery.current = null;
      recoveryRequest.current?.abort();
    };
  }, []);
  useEffect(() => {
    if (!index?.revision || playing || !index.themes.some(({ key }) => key === theme)) return;
    const request = new AbortController();
    setPacksIssue("");
    async function load() {
      const next = await readView(`${packsUrl}/${encodeURIComponent(theme)}`, request.signal);
      if (next.revision !== index.revision) { await readIndex(request.signal); return; }
      const last = next.packs.at(-1)?.band;
      setPacks((old) => [...next.packs, ...(old ?? []).filter((pack) => pack.band > last)]);
      if (!packs || packs.length <= 50) setMorePacks(next.packs.length === 50);
      // A restored selection can sit outside the contiguous pages. Keep the
      // addressed row separate so More packs still visits every intervening band.
      if (selected !== null && next.packs.length === 50 && selected > last &&
          !packs?.some(pack => pack.band === selected)) {
        const addressed = await readView(`${packsUrl}/${encodeURIComponent(theme)}?after=${selected - 1}`, request.signal);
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
    const session = index?.revision ? {
      dataset: index.dataset, revision: index.revision, theme, band: selectedBand, play, request,
    } : null;
    savePackSession(session);
    return session;
  }
  function cancelPresentation(keepStart = false) {
    presentationRevision.current += 1;
    catalogRetry.current = null;
    playRequest.current?.abort();
    startRequest.current?.abort();
    startRequest.current = null;
    playRequest.current = null;
    setStartIssue(null);
    setPlayIssue(null);
    setCheckingDecision(null);
    if (!keepStart) setPendingSuccessor(null);
  }
  function choose(band, abandonStart = false) {
    const keepStart = !abandonStart && Boolean(issue && pendingSuccessor && pendingSuccessor.theme === theme &&
      (band === null || band === pendingSuccessor.band));
    cancelPresentation(keepStart);
    if (!keepStart) remember(null, band);
    setSelected(band);
    setMembers(null);
    setMembersIssue("");
    if (!keepStart) setIssue("");
  }
  function showView(next) {
    if (currentView.current?.dataset !== next.dataset || currentView.current.play !== next.play) remember(next.play);
    currentView.current = next;
    setView(next);
    if (next.mode !== "first" || !next.result) return;
    if (members?.some((item) => item.puzzle === next.puzzle && !item.done)) {
      setPacks((old) => old?.map((pack) => pack.band === selected ? { ...pack, done: pack.done + 1 } : pack));
    }
    setMembers((old) => old && old.map((item) => item.puzzle === next.puzzle ? { ...item, done: true, resume: false } : item));
    setPendingPlays((old) => old.filter((item) => item.play !== next.play));
  }
  function activatePuzzle(read, selectedBand = selected) {
    remember(read.view.play, selectedBand);
    return restoreAddressedPlay.current?.(read.view, null, undefined, read);
  }
  async function loadMorePacks() {
    cancelPresentation();
    const signal = manualReads.current?.signal;
    const next = await readView(`${packsUrl}/${encodeURIComponent(theme)}?after=${packs.at(-1).band}`, signal);
    if (next.revision !== index.revision) { await readIndex(signal); return; }
    setPacks((old) => [...old, ...next.packs]);
    setMorePacks(next.packs.length === 50);
  }
  function sendSelected(command) {
    return foregroundDelivery.current?.(command) ?? null;
  }
  function tryPuzzle(member) {
    if (blocked || successorPending || packStartPending) return;
    cancelPresentation();
    const intent = { puzzle: member.puzzle, practice: member.done, request: crypto.randomUUID(),
      dataset: index.dataset, revision: index.revision };
    void run(async () => {
      setPendingSuccessor(remember(view?.play ?? null, selected, intent.request));
      const reply = await startPuzzle(intent, sendSelected);
      if (!mounted.current) return;
      setPendingSuccessor(null);
      // The receipt credits Start. Input resumes after reading that play's current view.
      if (reply) void activatePuzzle({ view: reply, verifyStart: true });
      else {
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
    const keepStart = Boolean(successorPending && issue);
    cancelPresentation(keepStart);
    if (!keepStart) remember(null);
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
  const playRecovery = playIssue && <p role="alert">{playIssue.message} <button onClick={playIssue.retry}>Retry</button></p>;
  const startRecovery = startIssue && <p role="alert">{startIssue.message} <button onClick={startIssue.retry}>Retry</button></p>;
  const displayedDecision = view && moveDecision(view);
  const blocked = view && (checkingDecision === displayedDecision || playIssue?.decision === displayedDecision);
  const nextPackButton = nextPack && <button disabled={busy} onClick={openNextPack}>Open next pack {band(nextPack)}</button>;
  if (view) return <PuzzleBoard key={view.play} view={view} scope="tactics" sounds={sounds} onView={showView}
    deliverCommand={sendSelected}
    onRefresh={async () => {
      const next = await resume(view.play, view.dataset);
      if (mounted.current && currentView.current === view) await activatePuzzle(next);
    }}
    onSolved={!busy && !issue && !blocked && !successorPending && !awaitingSelectedPack ? continueSolved : undefined}
    blocked={blocked}
    holdContinuation={overlayOpen}
    heading={<>
      <button disabled={busy} onClick={returnToPacks}>{selected !== null ? "Back to pack" : "Back to packs"}</button>
      <h2>Lichess puzzle</h2>
    </>}
    continuation={view.result?.rating === "Again" && view.mode === "first" && members && (following
      ? <button disabled={busy || blocked || successorPending} onClick={() => tryPuzzle(following)}>Next puzzle</button>
      : nextPackButton)}>
    {indexRecovery}
    {commandRecovery}
    {playRecovery}
    {startRecovery}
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
    {startRecovery}
    {!index && !issue && !indexIssue && <p role="status">Loading puzzle packs…</p>}
    {index?.revision === null && <p>Puzzle packs have not been imported.</p>}
    {index?.revision && <>
      <div className="pack-theme">
        <label htmlFor={`${panelPrefix}-theme`}>Theme</label>
        <select id={`${panelPrefix}-theme`} ref={themePicker} value={theme} disabled={busy} onChange={(event) => {
          setTheme(event.target.value);
          choose(null, true);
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
          <button disabled={busy} onClick={() => run(async () => {
            cancelPresentation();
            const resumed = await resume(item.play, index.dataset);
            if (!mounted.current) return;
            const belongsToPack = !members || members.some(member => member.puzzle === resumed.view.puzzle);
            if (!belongsToPack) choose(null);
            void activatePuzzle(resumed, belongsToPack ? selected : null);
          })}>Resume {item.puzzle}</button>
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
                ? <button className="primary" disabled={busy || packStartPending} onClick={() => tryPuzzle(nextMember)}>{nextMember.resume ? "Resume puzzle" : "Play next puzzle"}</button>
                : nextPackButton}
              <ul className="items">{members.map((member, offset) => <li key={member.puzzle}>
                <button disabled={busy || packStartPending || (!member.done && member.puzzle !== nextMember?.puzzle)}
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
