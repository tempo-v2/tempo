import React, { useEffect, useId, useLayoutEffect, useRef, useState } from "react";
import { readViewWithRetry, reservedCommand, visibleRead } from "./api.js";
import { ChessBoard, position } from "./board.jsx";
import { ExerciseLayout } from "./exercise_layout.jsx";
import { hasPendingPuzzleCommand, savePuzzleCommand } from "./puzzle-journal.js";
import { readPracticePlay, usePracticeVisibility, useWithheldResume, decodePuzzle, deliverPuzzleCommand, PuzzleBoard, iteratePuzzleRecovery } from "./puzzle_play.jsx";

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
const packAdmissions = new Map();
// Failed unrelated deliveries require a deliberate retry across Pack mounts.
const parkedPackCommands = new Map();
let packFailureNumber = 0;
const packSettlementObservers = new Map();
let packDeliveryRevision = 0;

const packPlayKey = (dataset, play) => JSON.stringify(["play", dataset, play]);
function packCommandKey({ kind, intent: { dataset, play, step, played, request } }) {
  return kind === "start" ? JSON.stringify([dataset, "start", request]) :
    JSON.stringify([dataset, "move", play, step, played]);
}

// A returning Pack must wait for an exact journal write already begun in this tab.
async function admitPackCommand(command) {
  const move = command.kind === "move";
  const key = move ? moveDecision(command.intent) : packCommandKey(command);
  while (packAdmissions.has(key)) await packAdmissions.get(key).catch(() => {});
  const admission = savePuzzleCommand("tactics", command, move);
  packAdmissions.set(key, admission);
  try { return await admission; }
  finally { packAdmissions.delete(key); }
}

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
  const { dataset, play, step } = command.intent;
  const key = packCommandKey(command);
  let journalPending;
  let checkedRevision;
  while (!signal.aborted && authorized()) {
    const exact = packDeliveries.get(key);
    if (exact) {
      if (!exact.finished) observePackDelivery(exact, command, onAccepted, signal);
      return exact.delivery;
    }
    if (journalPending === false) {
      parkedPackCommands.delete(key);
      return null;
    }
    const busy = recoveryLanes[lane];
    if (busy) {
      if (busy.finished) throw new DOMException("Previous delivery still in progress.", "TimeoutError");
      await busy.delivery.catch(() => {});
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
    const reservation = reservedCommand();
    const delivery = deliverPuzzleCommand("tactics", command, reply => {
      record.reply = reply;
      if (command.kind === "start") rememberAcceptedStart(reply, command);
      for (const accepted of record.listeners.keys()) accepted(reply, command);
    }, undefined, reservation.send).then(reply => {
      record.settled = true;
      parkedPackCommands.delete(key);
      if (command.kind === "move") notePackSettlement(packPlayKey(dataset, play), step);
      return reply;
    }).finally(() => {
      record.finished = true;
      for (const detach of record.listeners.values()) detach();
      reservation.release(() => {
        packDeliveries.delete(key);
        recoveryLanes[lane] = null;
      });
    });
    record.delivery = delivery;
    packDeliveries.set(key, record);
    recoveryLanes[lane] = record;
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
    savePackSession({ ...session, play: reply.play, request: null, acceptedRequest: intent.request,
      puzzle: intent.puzzle, practice: intent.practice });
  }
}

function nextUnfinished(members, exclude = null) {
  const available = member => member.puzzle !== exclude && (!member.done || member.resume);
  return members?.find(member => available(member) && member.resume) ?? members?.find(available);
}

function restoredSelection(saved, catalog) {
  if (saved && catalog && saved.dataset === catalog.dataset && saved.revision === catalog.revision &&
      catalog.themes.some(({ key }) => key === saved.theme)) {
    return { theme: saved.theme, band: Number.isSafeInteger(saved.band) ? saved.band : null };
  }
  return null;
}

export function TacticPacks({ onCapture, sounds, overlayOpen = false }) {
  usePracticeVisibility();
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
  const recoveryVisibility = useRef(null);
  const covered = useRef(overlayOpen);
  useLayoutEffect(() => {
    covered.current = overlayOpen;
    recoveryVisibility.current?.();
  }, [overlayOpen]);
  const playRequest = useRef(null);
  const startRequest = useRef(null);
  const manualResume = useRef(null);
  const restoreAddressedPlay = useRef(null);
  const releaseRecoveryClaims = useRef(null);
  const foregroundDelivery = useRef(null);
  const restoreRecoveredSelection = useRef(true);
  const restoringSelection = useRef(false);
  const catalogBasis = useRef(null);
  const contextDataset = useRef(null);
  const contextGeneration = useRef(0);
  function setContextDataset(dataset) {
    if (contextDataset.current !== dataset) contextGeneration.current++;
    contextDataset.current = dataset;
  }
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
    const next = await readViewWithRetry(packsUrl, signal);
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
  async function resume(id, dataset, signal, expected) {
    const observation = observePackSettlement(packPlayKey(dataset, id), signal);
    try {
      const reply = await readPracticePlay(id, signal);
      const resumed = decodePuzzle(reply, "tactics", { dataset: reply?.dataset, play: id,
        puzzle: expected?.puzzle, practice: expected?.practice });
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
    const page = await readViewWithRetry(`${playsUrl}?after=${after}`, signal);
    setPendingPlays((old) => after ? [...old, ...page] : page);
  }
  async function run(work) {
    if (running.current) return;
    running.current = true;
    retry.current = work;
    setBusy(true);
    setIssue("");
    try { await work(); retry.current = null; }
    catch (error) { if (mounted.current && error.name !== "AbortError") setIssue(error.message); }
    finally { running.current = false; if (mounted.current) setBusy(false); }
  }
  async function restoreCatalog(saved, signal, retryOnce = false) {
    catalogRetry.current = null;
    let basis;
    try {
      basis = await readViewWithRetry(packsUrl, signal);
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
        retry: () => restoreCatalog(savedPackSession(), manualReads.current.signal),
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
    let catalogRequest = new AbortController();
    manualReads.current = catalogRequest;
    let catalogNeedsLoad = true;
    let contextRequest = new AbortController();
    const visible = () => mounted.current && !document.hidden && !covered.current;
    restoringSelection.current = Number.isSafeInteger(initialSession?.band);
    function loadVisibleCatalog(retryOnce) {
      const request = catalogRequest;
      catalogNeedsLoad = true;
      void restoreCatalog(savedPackSession(), request.signal, retryOnce).finally(() => {
        if (!request.signal.aborted) catalogNeedsLoad = false;
      });
    }

    let contextRead;
    function readContext() {
      if (contextRead) return contextRead;
      const request = contextRequest;
      contextRead = readViewWithRetry("context", request.signal).then(({ dataset }) => {
        request.signal.throwIfAborted();
        if (typeof dataset !== "string" || !dataset) throw new Error("Tempo could not identify its current dataset. Retry.");
        setContextDataset(dataset);
        if (currentView.current && currentView.current.dataset !== dataset) showRecoveredPlay(null, request.signal);
        if (catalogBasis.current && catalogBasis.current.dataset !== dataset) {
          catalogBasis.current = null;
          setIndex(null); setSelected(null); setPacks(null); setRestoredPack(null); setMorePacks(false); setMembers(null);
          loadVisibleCatalog(false);
        }
        return dataset;
      }).finally(() => { if (contextRequest === request) contextRead = null; });
      return contextRead;
    }
    async function readPlay(address, signal) {
      try { return await resume(address.play, address.dataset, signal, address); }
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
    async function deliverAuthorized(lane, command, onAccepted, signal, eligible = () => true) {
      const dataset = command.intent.dataset;
      const generation = contextGeneration.current;
      const authorized = () => visible() && contextGeneration.current === generation && contextDataset.current === dataset && eligible();
      return deliverPackRecovery(lane, command, onAccepted, signal, authorized);
    }
    async function deliverAddressed(command, onAccepted, signal, foreground = false) {
      const dataset = contextDataset.current ?? await readContext();
      if (signal.aborted) return null;
      if (dataset !== command.intent.dataset) {
        if (foreground) throw new Error("This puzzle belongs to a different Tempo dataset.");
        return null;
      }
      const generation = contextGeneration.current;
      let reply;
      try { reply = await deliverAuthorized("selected", command, onAccepted, signal); }
      catch (error) {
        if (!signal.aborted && error.code === "stale_dataset" && contextGeneration.current === generation && contextDataset.current === dataset) setContextDataset(null);
        throw error;
      }
      if (!reply && foreground && !signal.aborted && contextDataset.current !== dataset) {
        throw new Error("This puzzle belongs to a different Tempo dataset.");
      }
      return reply;
    }
    foregroundDelivery.current = () => {
      const { signal } = contextRequest;
      return async command => {
        const requireVisible = () => {
          signal.throwIfAborted();
          if (!visible()) throw new DOMException("Puzzle delivery was suspended.", "AbortError");
        };
        requireVisible();
        try { return await deliverAddressed(command, undefined, signal, true); }
        finally { requireVisible(); }
      };
    };
    // Pack owns selection, retries, and delivery lanes. The shared iterator
    // returns journal facts and never calls back into Pack's private policy.
    async function recoverPackActions(scope, { onAccepted, onFailure, skip, authorized, deliverCommand, ...input }) {
      const iterator = iteratePuzzleRecovery(scope, input);
      let decision;
      for (;;) {
        if (input.signal.aborted || (authorized && !authorized())) {
          await iterator.return(false);
          return false;
        }
        const step = await iterator.next(decision);
        decision = undefined;
        if (input.signal.aborted || (authorized && !authorized())) {
          await iterator.return(false);
          return false;
        }
        if (step.done) return step.value;
        const event = step.value;
        if (event.kind === "progress") {
          input.page.after = event.key;
        } else if (event.kind === "failure") {
          // An addressed import may fail after this command is claimed by a
          // selected play. Only its current owner may publish or park it.
          if (!event.command || !skip?.(event.command, event.key)) onFailure?.(event.error, event.command);
        } else if (event.kind === "candidate") {
          decision = skip?.(event.command, event.key) ? "skip" : "deliver";
        } else if (event.kind === "deliver") {
          try {
            await deliverCommand(event.command, onAccepted, event.key);
            decision = true;
          } catch (error) {
            // The command may have been claimed while its delivery was in flight.
            // Its exact receipt remains authoritative, but only the current
            // owner may publish or park the failure.
            const ownsFailure = !input.signal.aborted && (!authorized || authorized()) &&
              !skip?.(event.command, event.key);
            if (ownsFailure) {
              onFailure?.(error, event.command);
              if (error.code === "stale_dataset") throw error;
            }
            decision = false;
          }
        }
      }
    }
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
      if (!address || !visible()) return;
      playRequest.current?.abort();
      if (claimedPlay && (claimedPlay.dataset !== address.dataset || claimedPlay.play !== address.play)) {
        releaseClaims(null, currentView.current);
      }
      const request = new AbortController();
      playRequest.current = request;
      const { signal } = request;
      let finishRead;
      const claim = { dataset: address.dataset, play: address.play, step: undefined,
        ready: new Promise(resolve => { finishRead = resolve; }) };
      const manual = manualResume.current?.address === address;
      // A not-yet-selected browser result can observe other Move settlement
      // during its first read. Its decision becomes selected when validated.
      claimedPlay = manual ? undefined : claim;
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
        let read = hydrated;
        if (!hydrated || hydrated.verifyStart) {
          read = manual ? await resume(address.play, address.dataset, signal) : await readPlay(address, signal);
        }
        for (let checked = 0; !signal.aborted; checked += 1) {
          claimedPlay = claim;
          const active = showRecoveredPlay(read.view, signal);
          claim.step = pending?.step ?? (active && !active.result ? active.step : null);
          finishRead();
          if (sweep?.waitingForPlay && sweep.dataset === claim.dataset && sweep.deferredPlay === claim.play) {
            sweep.waitingForPlay = false;
            complete = false;
            scheduleRecovery();
          }
          onResumed?.(active);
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
          await packAdmissions.get(moveDecision(pending));
          if (signal.aborted) return;
          let failure;
          const settled = await recoverPackActions("tactics", {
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
        if (!signal.aborted) setPlayIssue({ code: error.code, message: error.message, decision, retry: () => restorePlay(address, pending, onResumed) });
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
      if (!start || !visible() || startRequest.current) return;
      const request = new AbortController();
      startRequest.current = request;
      const { signal } = request;
      let accepted;
      let failure;
      setStartIssue(null);
      try {
        await packAdmissions.get(packCommandKey({ kind: "start", intent: start }));
        if (signal.aborted) return;
        const dataset = contextDataset.current ?? await readContext();
        if (signal.aborted) return;
        if (dataset !== start.dataset) {
          setPendingSuccessor(null);
          return;
        }
        const settled = await recoverPackActions("tactics", {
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

    let sweep;
    let retryParked;
    let timer;
    let wasVisible = false;
    let complete = false;
    const settlingDeselected = new Set();

    function rescanRecovery() {
      if (!mounted.current) return;
      if (sweep) retryParked = { dataset: sweep.dataset, through: sweep.retryThrough };
      sweep = undefined;
      complete = false;
      recoveryRequest.current?.abort();
      scheduleRecovery();
    }

    function recoverAfterSettlement(command, operation) {
      const key = packCommandKey(command);
      if (settlingDeselected.has(key)) return;
      settlingDeselected.add(key);
      function settled() {
        settlingDeselected.delete(key);
        rescanRecovery();
      }
      void operation.then(settled, settled);
    }

    function retryRecovery() {
      if (!visible() || recoveryRequest.current) return;
      retryParked = { dataset: sweep?.dataset, through: packFailureNumber };
      setContextDataset(null);
      sweep = undefined;
      complete = false;
      scheduleRecovery();
    }

    function scheduleRecovery() {
      if (!visible() || complete || recoveryRequest.current || timer !== undefined) return;
      timer = setTimeout(() => {
        timer = undefined;
        void recoverPage();
      }, 0);
    }

    async function recoverPage() {
      if (!visible()) return;
      const request = new AbortController();
      const { signal } = request;
      recoveryRequest.current = request;
      setRecovering(true);
      try {
        const dataset = contextDataset.current ?? await readContext();
        if (signal.aborted) return;
        if (sweep?.dataset !== dataset) {
          sweep = { dataset, saved: savedPackSession(), page: {},
            retryThrough: retryParked?.dataset === dataset ? retryParked.through : 0 };
          retryParked = undefined;
        }
        const scan = sweep;
        const generation = contextGeneration.current;
        const canPresent = () => !signal.aborted && restoreRecoveredSelection.current;
        const pendingDeferredClaim = () => scan.deferredPlay !== undefined &&
          claimedPlay?.dataset === dataset && claimedPlay.play === scan.deferredPlay &&
          claimedPlay.step === undefined ? claimedPlay : null;
        const pendingClaim = pendingDeferredClaim();
        if (pendingClaim) {
          await pendingClaim.ready;
          if (!signal.aborted && pendingDeferredClaim() === pendingClaim) {
            // Keep this range until an addressed retry establishes the active step.
            scan.waitingForPlay = true;
            complete = true;
          }
          return;
        }
        function skip(command, key) {
          const { kind, intent } = command;
          const commandKey = packCommandKey(command);
          if (settlingDeselected.has(commandKey)) return true;
          if (kind === "start") {
            const selected = pendingStart(savedPackSession());
            if (intent.dataset === selected?.dataset && intent.request === selected.request) {
              scan.skippedStart = commandKey;
              return true;
            }
          }
          if (kind === "move" && intent.dataset === claimedPlay?.dataset && intent.play === claimedPlay.play) {
            if (claimedPlay.step === undefined) {
              if (scan.deferredPlay === undefined) {
                if (scan.deferred?.play !== claimedPlay.play) scan.deferred = { play: claimedPlay.play, first: key, last: key };
                else {
                  if (indexedDB.cmp(key, scan.deferred.first) < 0) scan.deferred.first = key;
                  if (indexedDB.cmp(key, scan.deferred.last) > 0) scan.deferred.last = key;
                }
              }
              return true;
            }
            if (claimedPlay.step !== null && intent.step >= claimedPlay.step) {
              scan.skippedPlay = intent.play;
              return true;
            }
          }
          const parked = parkedPackCommands.get(commandKey);
          if (parked && parked.number > scan.retryThrough) {
            scan.failure ??= parked.error;
            return true;
          }
          return false;
        }
        const done = await recoverPackActions("tactics", {
          dataset, skip, signal, page: scan.page, play: scan.deferredPlay,
          authorized: () => visible() && contextGeneration.current === generation && contextDataset.current === dataset && !pendingDeferredClaim(),
          onAccepted: reply => {
            if (!canPresent()) return;
            scan.multiple ||= Boolean(scan.recovered && scan.recovered.play !== reply.play);
            scan.recovered = reply;
          },
          onFailure: (error, command) => {
            if (error.code === "stale_dataset" && !signal.aborted && contextGeneration.current === generation && contextDataset.current === dataset) setContextDataset(null);
            if (command) parkedPackCommands.set(packCommandKey(command), { error, number: ++packFailureNumber });
            scan.failure ??= error;
          },
          deliverCommand: (command, onAccepted, key) =>
            deliverAuthorized("unrelated", command, onAccepted, signal, () => !skip(command, key)),
        });
        if (signal.aborted) return;
        if (scan.failure) setRecoveryIssue({ message: scan.failure.message, retry: retryRecovery });
        if (!done) return;
        // Revisit only the addressed play after its read has determined the active step.
        if (scan.deferred && scan.deferredPlay === undefined) {
          const { play, first, last } = scan.deferred;
          scan.deferredPlay = play;
          scan.page = { first, last };
          return;
        }
        complete = true;
        if (!scan.failure) setRecoveryIssue(null);
        if (canPresent() && !scan.saved && !scan.multiple && scan.recovered) {
          const basis = catalogBasis.current;
          savePackSession({
            dataset, revision: basis?.dataset === dataset ? basis.revision : null, theme, band: null,
            play: scan.recovered.play,
          });
          void restorePlay(scan.recovered);
          scan.recovered = null;
        }
      } catch (error) {
        if (!signal.aborted) {
          complete = true;
          setRecoveryIssue({ message: error.message, retry: retryRecovery });
        }
      } finally {
        recoveryRequest.current = null;
        if (mounted.current) setRecovering(false);
        scheduleRecovery();
      }
    }

    function visibilityChanged() {
      const showing = visible();
      if (showing === wasVisible) return;
      wasVisible = showing;
      if (!showing) {
        clearTimeout(timer);
        timer = undefined;
        recoveryRequest.current?.abort();
        catalogRequest.abort();
        catalogRequest = new AbortController();
        manualReads.current = catalogRequest;
        contextRequest.abort();
        contextRequest = new AbortController();
        contextRead = null;
        setContextDataset(null);
        playRequest.current?.abort();
        playRequest.current = null;
        startRequest.current?.abort();
        startRequest.current = null;
        return;
      }
      if (catalogNeedsLoad) loadVisibleCatalog(true);
      // A completed pass is a snapshot of the work it saw. Other tabs may
      // have since added an earlier journal key.
      if (complete || sweep?.deferred) sweep = undefined;
      complete = false;
      const saved = savedPackSession();
      const explicit = manualResume.current;
      const address = explicit?.address ?? (saved?.acceptedRequest ? saved : currentView.current ?? saved);
      if (address?.dataset && Number.isSafeInteger(address.play) && address.play > 0) {
        void restorePlay(address, null, explicit?.onResumed ?? (() => {
          if (address === saved && saved.acceptedRequest) {
            setPendingSuccessor(pending => pending?.request === saved.acceptedRequest ? null : pending);
          }
        }));
      }
      void restoreStart(saved);
      scheduleRecovery();
    }
    function releaseClaims(start, view) {
      const play = claimedPlay;
      claimedPlay = undefined;
      const scan = sweep;
      let rescan = Boolean(play && scan?.dataset === play.dataset &&
        (scan.skippedPlay === play.play || scan.deferred?.play === play.play));
      if (start) {
        const command = { kind: "start", intent: start };
        const key = packCommandKey(command);
        const settling = packDeliveries.get(key)?.delivery ?? packAdmissions.get(key);
        if (settling) recoverAfterSettlement(command, settling);
        else rescan ||= scan?.skippedStart === key;
      }
      if (play) {
        for (const { command, delivery } of packMoveDeliveries(play.dataset, play.play)) {
          if (delivery === recoveryLanes.selected?.delivery) recoverAfterSettlement(command, delivery);
        }
      }
      if (rescan) rescanRecovery();
      const admission = view && packAdmissions.get(moveDecision(view));
      if (admission) {
        void admission.then(rescanRecovery, rescanRecovery);
      }
    }
    releaseRecoveryClaims.current = releaseClaims;
    recoveryVisibility.current = visibilityChanged;
    document.addEventListener("visibilitychange", visibilityChanged);
    visibilityChanged();
    return () => {
      mounted.current = false;
      recoveryVisibility.current = null;
      document.removeEventListener("visibilitychange", visibilityChanged);
      clearTimeout(timer);
      catalogRequest.abort();
      contextRequest.abort();
      startRequest.current?.abort();
      playRequest.current?.abort();
      restoreAddressedPlay.current = null;
      releaseRecoveryClaims.current = null;
      foregroundDelivery.current = null;
      recoveryRequest.current?.abort();
    };
  }, []);
  useEffect(() => {
    if (!index?.revision || playing || !index.themes.some(({ key }) => key === theme)) return;
    return visibleRead(async signal => {
      setPacksIssue("");
      try {
        const next = await readViewWithRetry(`${packsUrl}/${encodeURIComponent(theme)}`, signal);
        if (next.revision !== index.revision) { await readIndex(signal); return; }
        const last = next.packs.at(-1)?.band;
        setPacks((old) => [...next.packs, ...(old ?? []).filter((pack) => pack.band > last)]);
        if (!packs || packs.length <= 50) setMorePacks(next.packs.length === 50);
        // A restored selection can sit outside the contiguous pages. Keep the
        // addressed row separate so More packs still visits every intervening band.
        if (selected !== null && next.packs.length === 50 && selected > last &&
            !packs?.some(pack => pack.band === selected)) {
          const addressed = await readViewWithRetry(`${packsUrl}/${encodeURIComponent(theme)}?after=${selected - 1}`, signal);
          if (addressed.revision !== index.revision) { await readIndex(signal); return; }
          setRestoredPack(addressed.packs.find(pack => pack.band === selected) ?? null);
        }
        await readPending(0, signal);
      } catch (error) {
        if (!signal.aborted) setPacksIssue(error.message);
      }
    });
  }, [index, theme, refresh, retryPacks, playing]);
  useEffect(() => {
    if (selected === null || (playing && members) || !index?.revision) return;
    return visibleRead(async signal => {
      setMembersIssue("");
      try {
        const reply = await readViewWithRetry(`${packsUrl}/${encodeURIComponent(theme)}/${selected}`, signal);
        if (reply.revision !== index.revision) { await readIndex(signal); return; }
        const current = currentView.current;
        if (current && !reply.puzzles.some(member => member.puzzle === current.puzzle)) {
          setSelected(null);
          remember(current.play, null);
          return;
        }
        setMembers(reply.puzzles);
      } catch (error) {
        if (!signal.aborted) setMembersIssue(error.message);
      }
    });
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
    restoreRecoveredSelection.current = false;
    catalogRetry.current = null;
    manualResume.current = null;
    playRequest.current?.abort();
    startRequest.current?.abort();
    startRequest.current = null;
    playRequest.current = null;
    const abandonedStart = !keepStart && pendingStart(savedPackSession());
    if (abandonedStart) savePackSession({ ...abandonedStart, request: null });
    releaseRecoveryClaims.current?.(abandonedStart, currentView.current);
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
    selectBand(band);
    if (!keepStart) setIssue("");
  }
  function selectBand(band) {
    setSelected(band);
    setMembers(null);
    setMembersIssue("");
  }
  function resumePending(item) {
    cancelPresentation();
    setIssue("");
    const address = { dataset: index.dataset, play: item.play };
    const selection = {
      address,
      onResumed: view => {
        if (manualResume.current !== selection) return;
        manualResume.current = null;
        if (!view) return;
        const belongsToPack = !members || members.some(member => member.puzzle === view.puzzle);
        if (!belongsToPack) selectBand(null);
        remember(view.play, belongsToPack ? selected : null);
      },
    };
    manualResume.current = selection;
    void restoreAddressedPlay.current?.(address, null, selection.onResumed);
  }
  function showView(next) {
    if (currentView.current?.dataset !== next.dataset || currentView.current.play !== next.play) remember(next.play);
    currentView.current = next;
    setView(next);
    if (next.mode !== "first" || !next.result || next.correction?.guide) return;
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
    const next = await readViewWithRetry(`${packsUrl}/${encodeURIComponent(theme)}?after=${packs.at(-1).band}`, signal);
    if (next.revision !== index.revision) { await readIndex(signal); return; }
    setPacks((old) => [...old, ...next.packs]);
    setMorePacks(next.packs.length === 50);
  }
  function beginSelectedDelivery() {
    return foregroundDelivery.current?.() ?? (() => {
      throw new DOMException("Puzzle delivery was suspended.", "AbortError");
    });
  }
  function tryPuzzle(member) {
    if (blocked || successorPending || packStartPending) return;
    let send = beginSelectedDelivery();
    cancelPresentation();
    const intent = { puzzle: member.puzzle, practice: member.done && !member.resume, request: crypto.randomUUID(),
      dataset: index.dataset, revision: index.revision };
    void run(async () => {
      const deliver = send ?? beginSelectedDelivery();
      send = undefined;
      setPendingSuccessor(remember(view?.play ?? null, selected, intent.request));
      const saved = await admitPackCommand({ kind: "start", intent });
      const reply = await deliver(saved);
      if (!mounted.current) return;
      if (reply?.acceptedRequest) {
        currentView.current = null;
        setView(null);
        void restoreAddressedPlay.current?.(reply, null, () => setPendingSuccessor(null));
        return;
      }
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
  useWithheldResume(overlayOpen ? null : playIssue, playIssue?.retry);
  const playRecovery = playIssue && <p role="alert">{playIssue.message} <button onClick={playIssue.retry}>Retry</button></p>;
  const startRecovery = startIssue && <p role="alert">{startIssue.message} <button onClick={startIssue.retry}>Retry</button></p>;
  const displayedDecision = view && moveDecision(view);
  const blocked = view && (checkingDecision === displayedDecision || playIssue?.decision === displayedDecision);
  const nextPackButton = nextPack && <button disabled={busy} onClick={openNextPack}>Open next pack {band(nextPack)}</button>;
  if (view) return <PuzzleBoard key={view.play} view={view} scope="tactics" sounds={sounds} onView={showView}
    beginDelivery={beginSelectedDelivery}
    admitMove={admitPackCommand}
    onRefresh={() => {
      if (currentView.current && moveDecision(currentView.current) === displayedDecision) {
        return restoreAddressedPlay.current?.(view);
      }
    }}
    onSolved={!busy && !issue && !blocked && !successorPending && !awaitingSelectedPack ? continueSolved : undefined}
    blocked={blocked}
    holdContinuation={overlayOpen}
    heading={<>
      <button disabled={busy || Boolean(view.correction?.guide)} onClick={returnToPacks}>{selected !== null ? "Back to pack" : "Back to packs"}</button>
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
    {index?.revision === null && <div><p>Puzzle packs have not been imported. Packs are installed separately. Capture your own puzzle from a PGN or Lichess ID, or choose From your games.</p>
      {onCapture && <button onClick={onCapture}>Capture a puzzle</button>}</div>}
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
          <button disabled={busy} onClick={() => resumePending(item)}>Resume {item.puzzle}</button>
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
