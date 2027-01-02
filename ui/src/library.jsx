import { pgnBatches, moveText } from "./pgn_records.js";
import { PgnPicker } from "./pgn_picker.jsx";
import { issuedAnalysisPath, useCardDetail, useLegacyDraftPermission, useWorkspaceDisclosure } from "./analysis_source.js";
import { useBoardDetails } from "./exercise_layout.jsx";
import { AnalyzeLine, EditOpening, editorAddress, renderComparisonEditor } from "./edit_opening.jsx";
import { checkLineEditRecovery, deliverLineEdit, retryLineEditCleanup, terminalLineEditRejection, useLineEditStatus, usePendingLineEdit } from "./line_edit_journal.js";
import { mergeAnalysisBranches } from "./analysis_pgn.js";
import { StockfishContinuation } from "./stockfish_continuation.jsx";
import { useWorkspaceAnalysis, WorkspaceBoard, WorkspaceTools, useWorkspacePgnImport } from "./opening_workspace.jsx";
import { TempoDataTable } from "./tempo_data_table.jsx";
import { Study } from "./study.jsx";
import { TacticPacks } from "./tactic_packs.jsx";
import { GamePuzzles } from "./game_puzzles.jsx";
import React, { useCallback, useEffect, useEffectEvent, useLayoutEffect, useMemo, useRef, useState } from "react";
import { Chess } from "chess.js";
import { AUTHORING_ATTEMPT_MS, commandAttempt, disposableAttempt, readView, readViewWithRetry, readWorkspaceView, retryView, subscribeOpeningDisclosure, visibleOpeningReport, visibleRead } from "./api.js";
import { useNotifications } from "./notifications.jsx";
import { Replay, play, position } from "./board.jsx";
import { moveCue } from "./sounds.js";
import {
  isContinuationDraft, isContinuationSaveReceipt, isContinuationSaveRejection,
  retainContinuation, settleLineSave, settleReplacement, startLineSave,
} from "./opening_continuation.js";
import { repertoireKey, useRepertoirePages } from "./repertoire_pages.js";
import {
  checkRenameRecovery, deliverRename, repertoirePath, retryRenameCleanup, trimmedRepertoireName, usePendingRename,
} from "./repertoire_name.js";

const repertoireLinesPath = (book, dataset) => repertoirePath(book) + "/lines?" + new URLSearchParams({ dataset });

const emptyList = { rows: [], error: null, busy: false, more: false, disclosureChange: null, disclosureBasis: null };

function readListPage(endpoint, query, signal) {
  const suffix = query.size ? (endpoint.includes("?") ? "&" : "?") + query : "";
  return retryView(() => readWorkspaceView(endpoint + suffix, signal, { key: endpoint }), signal);
}

function useList(endpoint, dataset, onDisclosure) {
  const conceal = useEffectEvent(() => onDisclosure?.());
  const [list, setList] = useState(() => ({ ...emptyList, session: { endpoint, dataset } }));
  const { session } = list;
  if (session.endpoint !== endpoint || session.dataset !== dataset) {
    // A newly opened list must render without rows from its previous session.
    setList({ ...emptyList, session: { endpoint, dataset } });
  }
  const controller = useRef(null);
  const activeSession = useRef(session);
  useLayoutEffect(() => { activeSession.current = session; }, [session]);
  const load = useCallback((append = false) => {
    const current = controller.current;
    if (current?.session === activeSession.current) return current.read(append);
  }, []);
  const refresh = useCallback(expected => {
    if (expected === activeSession.current.endpoint) return load();
  }, [load]);

  useEffect(() => {
    if (!session.endpoint) return session.dataset ? subscribeOpeningDisclosure(conceal) : undefined;
    const { endpoint, dataset } = session;
    const puzzles = endpoint === "tactics";
    const protectedList = dataset || puzzles;
    let active = true;
    let request;
    let refresh = true;
    let tail;
    let basis;
    let retired = false;
    let timer;
    function update(project) {
      setList(prior => prior.session === session ? { ...prior, ...project(prior) } : prior);
    }
    async function read(append = false, polling = false) {
      if (!active || retired) return;
      if (!append) refresh = true;
      if (request || document.hidden || (append && !tail)) return;
      clearTimeout(timer);
      const current = new AbortController();
      request = current;
      const appendPage = append && !refresh;
      refresh = false;
      update(() => ({ busy: true }));
      try {
        const query = new URLSearchParams();
        if (appendPage) query.set("after", tail);
        if (dataset) query.set("disclosure_basis", appendPage ? basis : "");
        const reply = await readListPage(endpoint, query, current.signal);
        if (!active || current.signal.aborted || refresh) return;
        const page = dataset ? reply?.rows : reply;
        if (dataset && (reply?.kind !== "page" || !Array.isArray(page) ||
            typeof reply.disclosure_basis !== "string" || !reply.disclosure_basis ||
            (appendPage && reply.disclosure_basis !== basis))) {
          tail = undefined;
          basis = undefined;
          update(() => ({ ...emptyList, disclosureChange: Symbol(),
            error: { message: "Saved lines changed. Reload the list to continue.", append: false } }));
          return;
        }
        if (dataset && Array.isArray(page) && page.some(line => line?.dataset !== dataset)) {
          throw Object.assign(new Error("This repertoire belongs to another Tempo profile."), { code: "stale_dataset" });
        }
        // An empty puzzle tail has no disclosure facts. It ends pagination
        // without changing the authority of the rows already on screen.
        if (puzzles && appendPage && page.length === 0) {
          tail = undefined;
          update(() => ({ more: false, error: null }));
          return;
        }
        // Recheck the disclosure without replacing an unchanged paginated view.
        const nextBasis = puzzles ? (page[0]?.disclosure_basis ?? "clear") : reply.disclosure_basis;
        if (polling && nextBasis === basis && (basis || !tail)) return;
        if (puzzles && appendPage && nextBasis !== basis) {
          tail = basis = undefined;
          update(() => emptyList);
          refresh = true;
          return;
        }
        const disclosureChange = dataset && basis && reply.disclosure_basis !== basis ? Symbol() : null;
        if (protectedList) basis = nextBasis;
        tail = page.at(-1)?.id;
        update(({ rows }) => ({
          disclosureChange,
          disclosureBasis: basis,
          rows: appendPage ? [...rows, ...page] : page,
          more: page.length === 100,
          error: null,
        }));
      } catch (failure) {
        if (!active || current.signal.aborted) return;
        const error = { message: failure.message, append: appendPage, code: failure.code,
          retryable: !["stale_dataset", "opening_answer_withheld"].includes(failure.code) };
        if (error.code === "stale_dataset") {
          retired = true;
          update(() => ({ ...emptyList, error }));
        } else if (error.code === "opening_answer_withheld" || (protectedList && !refresh)) {
          tail = undefined;
          basis = undefined;
          update(() => ({ ...emptyList, disclosureChange: Symbol(), error: { ...error, append: false } }));
        } else if (!refresh) update(() => ({ error }));
      } finally {
        request = undefined;
        if (active) {
          update(() => ({ busy: false }));
          if (refresh && !document.hidden) void read();
          else if (protectedList && !retired && !document.hidden) timer = setTimeout(() => void read(false, true), 5000);
        }
      }
    }
    function visibilityChanged() {
      if (document.hidden) {
        clearTimeout(timer);
        if (request || protectedList) refresh = true;
        if (protectedList) {
          tail = undefined;
          basis = undefined;
          update(() => emptyList);
        }
        request?.abort();
      } else if (refresh) {
        void read();
      }
    }
    const unsubscribe = protectedList && subscribeOpeningDisclosure(() => {
      conceal();
      if (retired) return;
      tail = basis = undefined;
      update(() => emptyList);
      request?.abort();
      void read();
    });
    controller.current = { session, read };
    document.addEventListener("visibilitychange", visibilityChanged);
    void read();
    return () => {
      active = false;
      controller.current = null;
      clearTimeout(timer);
      unsubscribe?.();
      request?.abort();
      document.removeEventListener("visibilitychange", visibilityChanged);
    };
  }, [session]);
  const { rows, busy, more, error, disclosureChange, disclosureBasis } = list;
  return { rows, busy, more, error, disclosureChange, disclosureBasis, load, refresh };
}

export function More({ list }) {
  return <>{list.error && list.error.code !== "stale_dataset" && <p className="error" role="alert">{list.error.message}{" "}
    <button disabled={list.busy} onClick={() => list.load(list.error.append)}>Retry list</button></p>}
    {list.more && <button disabled={list.busy} onClick={() => list.load(true)}>Load more</button>}</>;
}

function LinePreview({ route }) {
  const preview = React.useMemo(() => {
    try {
      const first = position(route, 6).history().join(" ");
      return route.moves.length > 6 ? first + " …" : first;
    } catch {
      return "Move preview unavailable";
    }
  }, [route]);
  return <small>{preview}</small>;
}

const initial = { fen: new Chess().fen(), moves: [], start_at: 0 };
const lineNameLimit = 160;

function analysisLineName(route) {
  const board = new Chess(route.fen);
  const tokens = [];
  let length = 0;
  for (const uci of route.moves) {
    const number = board.moveNumber();
    const move = play(board, uci);
    const prefix = move.color === "w" ? number + "." : tokens.length === 0 ? number + "..." : "";
    const token = prefix + move.san;
    const nextLength = length + (tokens.length ? 1 : 0) + token.length;
    if (nextLength > lineNameLimit) {
      if (length + 2 > lineNameLimit) tokens.pop();
      return tokens.join(" ") + " …";
    }
    tokens.push(token);
    length = nextLength;
  }
  return tokens.join(" ");
}

function decodeOpeningPreview(body) {
  const incomplete = "The opening preview reply was incomplete. Try again.";
  if (typeof body?.fen !== "string" || !body.fen || !Array.isArray(body.moves)) {
    throw new Error(incomplete);
  }
  const route = { fen: body.fen, moves: body.moves };
  try {
    const game = new Chess(route.fen);
    for (const move of route.moves) {
      if (play(game, move).lan !== move) throw new Error(incomplete);
    }
  } catch {
    throw new Error(incomplete);
  }
  return route;
}

// A saved page or editor supplied the original moves. The draft can change
// its destination, branch or name without changing that read authority.
function useSavedDraftAuthorization(ref, dataset) {
  const disclosure = useWorkspaceDisclosure(Boolean(ref));
  const [proof, setProof] = useState(null);
  const [retry, setRetry] = useState(0);
  useEffect(() => {
    if (!ref || disclosure === null || !dataset || ref.dataset !== dataset) return;
    return visibleRead(async signal => {
      let allowed = false;
      const matches = line => line?.dataset === dataset && line.id === ref.id && line.revision === ref.revision;
      try {
        if (ref.kind === "edit") {
          const line = await readViewWithRetry("openings/edit?" + editorAddress(ref), signal, "openings/edit");
          allowed = line?.kind === "editable" && matches(line);
        } else if (ref.kind === "line") {
          const query = new URLSearchParams({ disclosure_basis: ref.after ? ref.basis : "" });
          if (ref.after) query.set("after", ref.after);
          const endpoint = repertoireLinesPath({ id: ref.repertoire, color: ref.color }, dataset);
          const page = await readListPage(endpoint, query, signal);
          allowed = page?.kind === "page" && Boolean(page.disclosure_basis) &&
            (!ref.after || page.disclosure_basis === ref.basis) && Array.isArray(page.rows) &&
            page.rows.some(row => matches(row) && row.repertoire_id === ref.repertoire && row.color === ref.color);
        }
      } catch { /* An unavailable source cannot authorize the retained moves. */ }
      if (!signal.aborted && !document.hidden) setProof({ ref, disclosure, allowed });
    });
  }, [ref, dataset, disclosure, retry]);
  const current = ref && ref.dataset === dataset && disclosure !== null && proof?.ref === ref && proof.disclosure === disclosure;
  return { authorized: !ref || Boolean(current && proof.allowed && !document.hidden),
    retry: current && !proof.allowed ? () => setRetry(n => n + 1) : null };
}

// The issued decision authorizes the handoff. Local edits can change the
// moves, so a draft cannot reconstruct that decision from its current route.
function useStudyDraftAuthorization(ref, dataset) {
  const path = ref && ref.dataset === dataset ? issuedAnalysisPath(ref) : null;
  const disclosure = useWorkspaceDisclosure(Boolean(path));
  const [proof, setProof] = useState(null);
  const [retry, setRetry] = useState(0);
  useCardDetail(disclosure === null ? null : path, result => {
    const allowed = result?.dataset === dataset && !result.withheld && result.boards?.length &&
      result.boards.every(board => Array.isArray(board?.route?.moves));
    setProof({ disclosure, path, allowed });
  }, () => setProof({ disclosure, path, allowed: false }), [disclosure, retry]);
  const current = path && disclosure !== null && proof?.path === path && proof.disclosure === disclosure;
  return { authorized: !document.hidden && current && proof.allowed,
    retry: current && !proof.allowed ? () => setRetry(n => n + 1) : null };
}

export function Openings({ learnSide, fromGame, beginCreate, onSaved, sounds, onContinuationDraft, onDiscardContinuation, onBackToBoard, onAuthor, readParkedDraft,
  continuationSettlement, onContinuationSaveSettled, onBrowserReplacementSettled, onStudyOpening, onSparLine, initialRepertoire, onContinueReply }) {
  const { notify, dismiss } = useNotifications();
  const renameToast = useRef(null);
  const renameView = useRef(0);
  const mounted = useRef(false);
  useEffect(() => {
    mounted.current = true;
    return () => {
      mounted.current = false;
      dismiss(renameToast.current);
    };
  }, [dismiss]);
  const [sideFilter, setSideFilter] = useState(fromGame ? undefined : learnSide);
  const [selectedRepertoire, setSelectedRepertoire] = useState(() => {
    const branch = fromGame?.source === "library" && fromGame.draftBranch;
    const book = branch ? { id: branch.repertoire, color: branch.color, dataset: branch.dataset,
      example_line: fromGame.destination?.example_line ?? "Repertoire" } : initialRepertoire;
    return book ? { ...book, key: repertoireKey(book) } : null;
  });
  const [rename, setRename] = useState(null);
  const [renameBusy, setRenameBusy] = useState(false);
  const [renameError, setRenameError] = useState("");
  const [nameRefreshFailure, setNameRefreshFailure] = useState(null);
  const [nameRefresh, setNameRefresh] = useState(null);
  const [draft, setDraft] = useState(() => fromGame ? {
    fen: fromGame.fen, moves: fromGame.moves, start_at: fromGame.start_at,
    ...(fromGame.variations?.length ? { variations: fromGame.variations } : {}),
  } : initial);
  const [draftBranch, setDraftBranch] = useState(fromGame?.source === "library" ? fromGame.draftBranch ?? null : null);
  const [continuation, setContinuation] = useState(() => isContinuationDraft(fromGame) ? {
    source: fromGame.source, dataset: fromGame.dataset, id: fromGame.continuationId,
    uncoveredReply: fromGame.uncoveredReply, analysisRef: fromGame.analysisRef, savedRef: fromGame.savedRef,
  } : null);
  const gameDraft = continuation?.source === "game";
  const studyDraft = continuation?.source === "study";
  const analysisRef = continuation?.analysisRef;
  const studyProof = useStudyDraftAuthorization(analysisRef, continuation?.dataset);
  const savedRef = continuation?.savedRef;
  const savedProof = useSavedDraftAuthorization(savedRef, continuation?.dataset);
  // Predecessor Browser and game drafts could carry protected content
  // without an address. Current ordinary drafts explicitly carry null.
  const legacy = studyDraft && !analysisRef ||
    (gameDraft || continuation?.source === "browser") && !savedRef && analysisRef === undefined;
  const legacyAllowed = useLegacyDraftPermission(legacy ? continuation.dataset : null);
  const studyConcealed = !savedProof.authorized || (legacy ? !legacyAllowed : Boolean(analysisRef && !studyProof.authorized));
  const libraryDraft = continuation?.source === "library" || studyDraft;
  const uncoveredReply = continuation?.uncoveredReply;
  const continuationDataset = continuation?.dataset;
  const continuationId = continuation?.id;
  const [creating, setCreating] = useState(Boolean(fromGame || beginCreate));
  const [draftPaused, setDraftPaused] = useState(false);
  const [analysisPly, setAnalysisPly] = useState(null);
  const [analysisLineChanged, setAnalysisLineChanged] = useState(false);
  const [selectedEdit, setEditing] = useState(null);
  const [confirmedReply, setConfirmedReply] = useState(null);
  const [selectedLine, setOpening] = useState(null);
  const [savedAnalysisProof, setSavedAnalysisProof] = useState(null);
  const [savedAnalysisCheck, setSavedAnalysisCheck] = useState(null);
  const [dataset, setDataset] = useState(null);
  const [contextVerified, setContextVerified] = useState(false);
  const [libraryProfileChanged, setLibraryProfileChanged] = useState(false);
  const catalogDataset = contextVerified && !libraryProfileChanged ? dataset : null;
  const scopedRepertoire = catalogDataset && selectedRepertoire?.dataset === catalogDataset ? selectedRepertoire : null;
  const list = useList(scopedRepertoire ? repertoireLinesPath(scopedRepertoire, catalogDataset) : null, catalogDataset, () => {
    // A Study notification invalidates permission to display the saved line.
    // Keep the private draft mounted until the addressed read settles.
    setSavedAnalysisProof(proof => proof && { ...proof });
    setSavedAnalysisCheck(null);
    concealSavedView(undefined, true, true);
  });
  const [draftDataset, setDraftDataset] = useState(fromGame?.dataset ?? null);
  const matchingDraftDataset = !draftDataset || dataset === draftDataset;
  const { rows: repertoires, more: moreRepertoires, busy: loadingRepertoires,
    error: repertoireFailure, load: loadRepertoires, updateName } = useRepertoirePages(
    undefined, Boolean(catalogDataset && matchingDraftDataset && list.error?.code !== "stale_dataset"), sideFilter, catalogDataset);
  const catalogChanged = libraryProfileChanged || repertoireFailure?.code === "stale_dataset" || list.error?.code === "stale_dataset";
  useEffect(() => {
    if (catalogChanged) setLibraryProfileChanged(true);
  }, [catalogChanged]);
  const canUseLibrary = Boolean(catalogDataset) && !catalogChanged;
  const activeSavedAnalysis = selectedEdit && !selectedEdit.initialMovement
    ? selectedEdit : analysisPly !== null ? selectedLine : null;
  const retainedAnalysis = activeSavedAnalysis && savedAnalysisProof?.line === activeSavedAnalysis;
  const savedAnalysisAuthorized = Boolean(!document.hidden && canUseLibrary && (!retainedAnalysis ||
    savedAnalysisCheck?.line === activeSavedAnalysis && savedAnalysisCheck.ready));
  const editing = canUseLibrary || retainedAnalysis && selectedEdit === activeSavedAnalysis ? selectedEdit : null;
  const opening = canUseLibrary || retainedAnalysis && selectedLine === activeSavedAnalysis ? selectedLine : null;
  const draftProfileChanged = Boolean(draftDataset &&
    (dataset && !matchingDraftDataset || catalogChanged));
  const canUseDraftProfile = contextVerified && matchingDraftDataset && !catalogChanged &&
    (!continuation || Boolean(continuationDataset && continuationId));
  const selectedBook = canUseLibrary && scopedRepertoire
    ? repertoires.find(entry => repertoireKey(entry) === scopedRepertoire.key) ?? scopedRepertoire : null;
  const [destination, setDestination] = useState(fromGame?.destination ?? (fromGame ? null : "new"));
  const choiceKey = repertoireKey;
  const saveDestination = destination === "new" || !destination ? null
    : repertoires.find(entry => choiceKey(entry) === choiceKey(destination)) ?? destination;
  const canShowDestination = canUseLibrary && canUseDraftProfile;
  const choices = !canShowDestination ? [] : saveDestination &&
    !repertoires.some(entry => choiceKey(entry) === choiceKey(saveDestination))
    ? [saveDestination, ...repertoires] : repertoires;
  const [name, setName] = useState(() => fromGame?.source === "browser"
    ? fromGame.name || null : fromGame?.name ?? "");
  const [newColor, setColor] = useState(fromGame?.color ?? learnSide ?? "white");
  const color = saveDestination?.color ?? newColor;
  const [startingText, setStartingText] = useState("");
  const [ply, setPly] = useState(0);
  const [draftError, setDraftError] = useState("");
  const [lineEditError, setLineEditError] = useState("");
  const [replyConflict, setReplyConflict] = useState(null);
  const [replacementPreview, setReplacementPreview] = useState(null);
  const [replacementEntry, setReplacementEntry] = useState(fromGame?.replacementEntry ?? null);
  const [replacementSaved, setReplacementSaved] = useState(Boolean(fromGame?.replacementSaved));
  const [saveRequest, setSaveRequest] = useState(fromGame?.saveRequest ?? null);
  const [saveSuperseded, setSaveSuperseded] = useState(false);
  const [parkGameEdits, setParkGameEdits] = useState(Boolean(fromGame?.resumed));
  useLayoutEffect(() => {
    if (!continuation || continuationSettlement?.dataset !== continuationDataset ||
      continuationSettlement.continuationId !== continuationId) return;
    if (replacementEntry && JSON.stringify(continuationSettlement.replacementCommand) === JSON.stringify(replacementEntry.command)) {
      setReplacementEntry(null);
      if (continuationSettlement.accepted) setReplacementSaved(true);
      setReplacementPreview(null);
      setReplyConflict(null);
      setDraftError(continuationSettlement.accepted ? "" : continuationSettlement.error);
      return;
    }
    if (!saveRequest || JSON.stringify(continuationSettlement.saveRequest) !== JSON.stringify(saveRequest)) return;
    setSaveRequest(null);
    if (continuationSettlement.accepted) {
      setContinuation(null);
      setDraftDataset(null);
      setCreating(false);
      setDraftPaused(false);
    } else {
      if (gameDraft) setParkGameEdits(true);
      setDraftError(continuationSettlement.error);
    }
  }, [continuation, continuationDataset, continuationId, continuationSettlement, gameDraft, replacementEntry, saveRequest]);
  const holdDraft = Boolean(replacementEntry || saveRequest);
  const retainedDestination = fromGame && "retainedDestination" in fromGame ? fromGame.retainedDestination : fromGame?.destination;
  const browserDataset = continuation?.source === "browser" ? continuationDataset : null;
  const [busy, setBusy] = useState(false);
  const [checkingReplacement, setCheckingReplacement] = useState(false);
  const sourceRequest = useRef(null);
  const draftHeading = useRef(null);
  useEffect(() => {
    if (gameDraft || studyDraft) draftHeading.current?.focus();
  }, []);
  const [lastSave, setLastSave] = useState(null);
  const [savedRevision, setSavedRevision] = useState(0);
  useLayoutEffect(() => sounds.cancel, [sounds, opening, color]);
  const savedBranchVisible = !draftBranch || (canUseLibrary && list.rows.some(line =>
    line.id === draftBranch.line && line.dataset === draftBranch.dataset &&
    line.repertoire_id === draftBranch.repertoire && line.color === draftBranch.color &&
    line.route.fen === draft.fen && draft.start_at <= line.route.moves.length &&
    line.route.moves.slice(0, draft.start_at).every((move, ply) => draft.moves[ply] === move)));
  const draftOpen = creating && !draftPaused && !opening && savedBranchVisible;
  const drafting = draftOpen && !studyConcealed;
  const useAnalysisName = drafting && Boolean(browserDataset && saveDestination) && name === null && !saveRequest;
  const defaultName = useMemo(() => useAnalysisName ? analysisLineName(draft) : "", [draft, useAnalysisName]);
  const displayedName = saveRequest?.name ?? name ?? defaultName;
  const draftPresentation = useRef(0);
  useLayoutEffect(() => {
    draftPresentation.current += 1;
    if (sourceRequest.current) cancelSource();
  }, [draft, draftOpen, editing, dataset, destination]);
  // Concealment cancels previews, but an in-progress journal handoff still
  // belongs to this editor and must retain the original command identity.
  useLayoutEffect(() => {
    if (studyConcealed && sourceRequest.current) cancelSource();
  }, [studyConcealed]);
  function captureDraftPresentation() {
    const origin = draftPresentation.current;
    return () => mounted.current && draftPresentation.current === origin;
  }
  const [draftCursor, setDraftCursor] = useState(null);
  const draftPly = Math.min(draftCursor ?? draft.moves.length, draft.moves.length);
  const shownDraft = { fen: draft.fen, moves: draft.moves.slice(0, draftPly) };
  const draftGame = useMemo(() => position(shownDraft), [draft.fen, draft.moves, draftPly]);
  const game = drafting ? draftGame : null;
  const draftHistory = drafting ? position(draft).history({ verbose: true }) : [];
  const [showDraftAnalysis, setShowDraftAnalysis] = useState(false);
  const [draftComparing, setDraftComparing] = useState(false);
  useLayoutEffect(() => {
    if (!creating || draftPaused || selectedLine || !showDraftAnalysis) setDraftComparing(false);
  }, [creating, draftPaused, selectedLine, showDraftAnalysis]);
  const optionalDraftEnabled = drafting && canUseDraftProfile && draftPly >= draft.start_at && !busy && !holdDraft;
  const canExtendDraft = drafting && draftPly >= draft.start_at && !busy && !holdDraft && !draftComparing;
  const draftToolAddress = useMemo(() => ({
    enabled: optionalDraftEnabled && !draftComparing,
    key: JSON.stringify([dataset, continuationId, destination, color, draft.start_at, draft.fen, draft.moves.slice(0, draftPly)]),
  }), [optionalDraftEnabled, draftComparing, dataset, continuationId, destination, color, draft, draftPly, showDraftAnalysis]);
  const currentDraftTool = useRef(draftToolAddress);
  useLayoutEffect(() => { currentDraftTool.current = draftToolAddress; }, [draftToolAddress]);

  // Retained single-position drafts store alternatives as move arrays.
  function alternativeRoutes() {
    return (draft.variations ?? []).map(branch =>
      Array.isArray(branch) ? { fen: draft.fen, moves: branch } : branch);
  }
  function mergeAtCurrentPosition(incoming) {
    const routes = alternativeRoutes();
    const [selected, ...alternatives] = mergeAnalysisBranches(
      [draft.moves, ...routes.filter(r => r.fen === draft.fen).map(r => r.moves)], incoming);
    if (selected) editDraft({ ...draft, moves: selected, variations: [
      ...alternatives.map(moves => ({ fen: draft.fen, moves })),
      ...routes.filter(r => r.fen !== draft.fen),
    ] });
  }
  function showAlternative(index) {
    const routes = alternativeRoutes();
    const [selected] = routes.splice(index, 1);
    editDraft({ ...draft, ...selected, variations: [{ fen: draft.fen, moves: draft.moves }, ...routes] });
  }
  function useAnalyzedDraft(moves, variations = []) {
    if (!mounted.current || document.hidden || !draftToolAddress.enabled || currentDraftTool.current !== draftToolAddress) return;
    if ([moves, ...(variations ?? [])].some(branch => branch.length < draft.start_at ||
        draft.moves.slice(0, draft.start_at).some((move, index) => branch[index] !== move))) return;
    mergeAtCurrentPosition([moves, ...(variations ?? [])]);
  }

  const draftAnalysis = useWorkspaceAnalysis({ game: draftGame, route: shownDraft,
    book: saveDestination, dataset, pauseEngine: studyConcealed, active: optionalDraftEnabled && showDraftAnalysis && !draftComparing });

  const pgnImport = useWorkspacePgnImport({ route: shownDraft, color,
    active: optionalDraftEnabled && showDraftAnalysis && !draftComparing,
    scope: [dataset, continuationId, destination === "new" ? "new" : saveDestination?.id,
      saveDestination?.color, color, draft.start_at, draftBranch?.line, creating, draftPaused, showDraftAnalysis, catalogChanged],
    onImport: useAnalyzedDraft, onChoose: useAnalyzedDraft });

  function appendMove(move) {
    if (!canExtendDraft) return;
    const board = position(shownDraft);
    const played = play(board, move);
    sounds.play(moveCue(played, board));
    if (draft.moves[draftPly] === move) { setDraftCursor(draftPly + 1); return; }
    mergeAtCurrentPosition([[...shownDraft.moves, move]]);
    setDraftCursor(draftPly + 1);
  }

  function cancelSource() {
    sourceRequest.current?.abort();
    sourceRequest.current = null;
    setCheckingReplacement(false);
  }
  const concealSavedView = useEffectEvent((scope, preserveAnalysis = false, disclosureOnly = false) => {
    if (!scope && !disclosureOnly && renameToast.current) {
      dismiss(renameToast.current);
      renameToast.current = null;
    }
    const inScope = line => line && (!scope ||
      line.repertoire_id === scope.id && line.color === scope.color && line.dataset === scope.dataset);
    if (inScope(selectedLine) && !(preserveAnalysis && retainedAnalysis && selectedLine === activeSavedAnalysis)) {
      setOpening(null);
      setAnalysisPly(null);
      setAnalysisLineChanged(false);
      setPly(0);
    }
    if (inScope(selectedEdit) && !(preserveAnalysis && retainedAnalysis && selectedEdit === activeSavedAnalysis)) setEditing(null);
    if (!scope || (confirmedReply?.book.id === scope.id && confirmedReply.book.color === scope.color)) {
      setConfirmedReply(null);
    }
    if (!scope || (saveDestination?.id === scope.id && saveDestination.color === scope.color)) {
      if (!disclosureOnly || checkingReplacement) cancelSource();
      setReplacementPreview(null);
      setReplyConflict(null);
    }
  });
  useLayoutEffect(() => {
    if (!canUseLibrary) concealSavedView(undefined, !catalogChanged);
    else if (list.disclosureChange || list.error?.code === "opening_answer_withheld") {
      const retryAnalysis = retainedAnalysis && list.error?.retryable;
      if (retryAnalysis) {
        setSavedAnalysisCheck({ line: activeSavedAnalysis, error: list.error.message });
      }
      const keepEditor = retainedAnalysis && selectedEdit === activeSavedAnalysis;
      if (keepEditor && !retryAnalysis) setSavedAnalysisCheck(null);
      concealSavedView(selectedRepertoire, retryAnalysis || keepEditor);
    }
  }, [canUseLibrary, catalogChanged, list.disclosureChange, list.error, selectedRepertoire, retainedAnalysis, activeSavedAnalysis, selectedEdit]);
  useEffect(() => {
    const hide = () => {
      if (document.hidden) {
        setSavedAnalysisCheck(null);
        setContextVerified(false);
      }
    };
    document.addEventListener("visibilitychange", hide);
    return () => {
      document.removeEventListener("visibilitychange", hide);
      sourceRequest.current?.abort();
    };
  }, []);


  function beginSource() {
    cancelSource();
    const request = new AbortController();
    sourceRequest.current = request;
    return request;
  }

  function finishSource(request) {
    if (sourceRequest.current !== request) return false;
    sourceRequest.current = null;
    return true;
  }

  function editDraft(next) {
    setDraftCursor(null);
    cancelSource();
    setReplyConflict(null);
    setReplacementPreview(null);
    setDraft(next);
  }
  function keepWithout(index) {
    const branches = [{ fen: draft.fen, moves: draft.moves }, ...alternativeRoutes()];
    if (!Number.isInteger(index) || !branches[index] || branches.length < 2) return;
    branches.splice(index, 1);
    setDraftError("");
    editDraft({ ...draft, ...branches[0], variations: branches.slice(1) });
  }
  function conflictChoices() {
    if (!replyConflict) return null;
    const { saved, proposed, branch, other_branch: other } = replyConflict;
    const canChoose = !busy && !holdDraft && draft.variations?.length && Number.isInteger(branch);
    return <section aria-label="Review reply conflict">
      <p>{other == null ? "Saved reply" : "Branch " + (other + 1)} <strong>{saved}</strong> · Proposed reply <strong>{proposed}</strong></p>
      {canChoose && <button type="button" onClick={() => keepWithout(branch)}>
        Keep {saved} and remove branch {branch + 1} from draft</button>}
      {canChoose && Number.isInteger(other) && other !== branch &&
        <button type="button" onClick={() => keepWithout(other)}>Keep {proposed} and remove branch {other + 1} from draft</button>}
    </section>;
  }
  function addLine(source, branchAt) {
    setLastSave(null);
    setCreating(true);
    setDraftPaused(false);
    setContinuation(null);
    setDraftDataset(null);
    setStartingText("");
    const branching = branchAt !== undefined;
    setDraftBranch(branching ? { line: source.id, dataset: source.dataset,
      repertoire: source.repertoire_id, color: source.color } : null);
    editDraft(branching ? {
      ...source.route, moves: source.route.moves.slice(0, branchAt), start_at: branchAt,
    } : initial);
    setName(branching ? Array.from(source.name).slice(0, 150).join("") + " variation" : "");
    setColor(source.color);
    setDestination({ id: source.repertoire_id, color: source.color,
      example_line: source.repertoire_example ?? source.name });
    setDraftError("");

    setOpening(null);
  }
  function resetDraft(next) {
    sounds.cancel();
    editDraft(next);
  }
  function changeStartingText(text) {
    cancelSource();
    setStartingText(text);
  }
  async function loadCollection(blob, signal, progress) {
    const request = beginSource();
    const cancel = () => request.abort();
    signal.addEventListener("abort", cancel, { once: true });
    try {
      const unique = new Map();
      for await (const {start,end} of pgnBatches(blob, request.signal, undefined, 262144)) {
        progress("Loading openings " + Math.floor(100 * start / blob.size) + "%");
        const pgn = await moveText(blob.slice(start,end), request.signal);
        const body = await disposableAttempt("openings/pgn", { pgn, collection: true }, request.signal, AUTHORING_ATTEMPT_MS);
        for (const branch of body.routes) {
          unique.set(JSON.stringify([branch.fen, branch.moves]), branch);
        }
      }
      request.signal.throwIfAborted();
      if (!unique.size) throw new Error("No opening lines found.");
      if (!await detachGameDraft(request.signal) || request.signal.aborted) return;
      sounds.cancel();
      const [first,...variations] = unique.values();
      setDraftBranch(null);
      setOpening(null);
      setDraftError("");
      setStartingText("");
      editDraft({ ...draft, ...first, variations, start_at:0 });
      notify(unique.size + " distinct lines loaded. Review before saving.");
    } finally {
      signal.removeEventListener("abort",cancel);
      finishSource(request);
    }
  }

  async function chooseStart(useExistingMoves = false) {
    if (busy || holdDraft) return;
    const request = beginSource();
    setDraftError("");
    setReplyConflict(null);
    try {
      let route;
      try { route = { fen: new Chess(startingText.trim()).fen(), moves: [] }; }
      catch {
        const body = await disposableAttempt("openings/pgn", { pgn: startingText, ...(useExistingMoves ? { variations: true } : {}) }, request.signal, AUTHORING_ATTEMPT_MS);
        if (request.signal.aborted) return;
        route = decodeOpeningPreview(body.main ?? body);
        if (useExistingMoves && body.main) {
          route.variations = body.variations.map(entry => {
            const branch = decodeOpeningPreview(entry);
            if (branch.fen !== route.fen) throw new Error("The variation starts from a different position.");
            return branch.moves;
          });
        }
      }
      if (!await detachGameDraft(request.signal) || request.signal.aborted) return;
      sounds.cancel();
      setDraftBranch(null);
      setDraft({ ...draft, variations: [], ...route, start_at: useExistingMoves ? 0 : route.moves.length });
      setOpening(null);
      notify(useExistingMoves && route.moves.length ? "Moves loaded." : "Position loaded. Play your continuation.");
    } catch (error) {
      if (!request.signal.aborted) setDraftError(error.message);
    } finally {
      finishSource(request);
    }
  }
  function continuationDraft(overrides = {}) {
    return { ...draft, name, color, destination, source: continuation?.source, dataset: continuationDataset,
      ...(savedRef ? { savedRef } : {}), ...(analysisRef !== undefined ? { analysisRef } : {}), ...(gameDraft ? { uncoveredReply } : {}), ...(draftBranch ? { draftBranch } : {}),
      continuationId, replacementEntry, replacementSaved, saveRequest, retainedDestination,
      possibleReplacement: fromGame?.possibleReplacement, ...overrides };
  }
  const parkContinuationDraft = useEffectEvent(() => {
    if (!onContinuationDraft) return;
    try {
      onContinuationDraft(continuationDraft());
    } catch {
      if (replacementEntry) setDraftError("This browser could not retain the continuation for replacement recovery.");
    }
  });
  useEffect(() => {
    if (drafting && !saveSuperseded && (browserDataset || (libraryDraft || gameDraft && parkGameEdits) && !holdDraft)) parkContinuationDraft();
  }, [draft, name, color, destination, replacementEntry, replacementSaved, saveRequest, drafting,
    saveSuperseded, browserDataset, gameDraft, libraryDraft, parkGameEdits, holdDraft]);

  async function effectiveStart(signal) {
    if (!browserDataset || !saveDestination) return browserDataset && destination === "new" ? 0 : draft.start_at;
    if (retainedDestination && choiceKey(retainedDestination) === choiceKey(saveDestination)) return draft.start_at;
    // A different destination has no verified common authored lead-in. Publish
    // every branch from the shared root and let the writer check its replies.
    if (draft.variations?.length) return 0;
    const reply = await disposableAttempt("openings/browse/anchor", {
      dataset: browserDataset, moves: draft.moves, book: { id: saveDestination.id, color: saveDestination.color },
    }, signal);
    if (reply.kind === "withheld") throw new Error("Finish the active Study exercise before checking this position.");
    if (reply.kind === "covered") throw new Error("These moves are already in this repertoire.");
    if (reply.kind !== "branch") throw new Error("Could not check this repertoire. Try again.");
    return reply.start_at;
  }

  async function readReplacement(startAt, signal) {
    if (!browserDataset || !saveDestination) return null;
    const preview = await disposableAttempt("openings/browse/conflict", { dataset: browserDataset, moves: draft.moves,
      start_at: startAt, book: { id: saveDestination.id, color: saveDestination.color } },
    signal);
    if (preview.kind === "conflict" && preview.witness) return preview;
    if (preview.kind === "clear") return null;
    if (preview.kind === "withheld") throw new Error("Finish the active Study exercise before reviewing this replacement.");
    throw new Error("The saved reply changed or could not be located. Review the repertoire and try again.");
  }

  async function checkReplacement() {
    const originActive = captureDraftPresentation();
    const request = beginSource();
    const { signal } = request;
    setCheckingReplacement(true);
    setDraftError("");
    try {
      const start = await effectiveStart(signal);
      if (!originActive() || signal.aborted) return;
      const preview = await readReplacement(start, signal);
      if (!originActive() || signal.aborted) return;
      setReplacementPreview(preview);
      if (preview) previewReplacement(preview);
      else setDraftError("There is no current reply conflict. You can add the line.");
    } catch (error) {
      if (originActive() && !signal.aborted) setDraftError(error.message);
    } finally {
      if (finishSource(request) && mounted.current) setCheckingReplacement(false);
    }
  }

  async function previewRejectedReplacement(startAt, originActive) {
    const previewRead = beginSource();
    const { signal } = previewRead;
    setCheckingReplacement(true);
    try {
      const preview = await readReplacement(startAt, signal);
      if (!originActive() || signal.aborted) return;
      setReplacementPreview(preview);
      if (!preview) setDraftError("The saved reply changed. Review the repertoire and try again.");
    } catch {
      if (originActive() && !signal.aborted) setDraftError("Could not locate the saved reply. Keep your draft and try again.");
    } finally {
      if (finishSource(previewRead) && mounted.current) setCheckingReplacement(false);
    }
  }

  async function save(event) {
    event.preventDefault();
    if (draftComparing || busy || saveSuperseded || !destination || !canUseDraftProfile || (saveDestination && !canUseLibrary) ||
      (browserDataset && replacementEntry)) return;
    const originActive = captureDraftPresentation();
    cancelSource();
    setDraftError("");
    setReplyConflict(null);
    setReplacementPreview(null);

    setBusy(true);
    const saveDataset = continuationDataset ?? draftDataset ?? dataset;
    const saveSource = continuation?.source ?? "library";
    const saveId = continuationId ?? crypto.randomUUID();
    const request = saveRequest ?? {
      name: displayedName, color: saveDestination?.color ?? color, route: { fen: draft.fen, moves: draft.moves }, start_at: draft.start_at,
      ...(draft.variations?.length ? { variations: alternativeRoutes() } : {}),
      dataset: saveDataset, request: crypto.randomUUID(),
      destination: destination === "new" ? { kind: "new" } : { kind: "existing", repertoire_id: saveDestination.id },
    };
    const saveCheckpoint = () => continuationDraft({
      source: saveSource, dataset: saveDataset, continuationId: saveId, saveRequest: request,
    });
    let result;
    let savePrepared = Boolean(saveRequest);
    try {
      if (!saveRequest) {
        const anchorRequest = beginSource();
        try {
          request.start_at = await effectiveStart(anchorRequest.signal);
        } catch (error) {
          if (anchorRequest.signal.aborted) return;
          throw error;
        } finally {
          finishSource(anchorRequest);
        }
        if (anchorRequest.signal.aborted || !originActive()) return;
        if (request.start_at >= request.route.moves.length) throw new Error("Play your reply before saving the continuation.");
        if (!continuation && readParkedDraft?.(saveDataset)) {
          throw new Error("Resume or discard the retained opening continuation before starting another save.");
        }
        const checkpoint = saveCheckpoint();
        await retainContinuation(checkpoint);
        savePrepared = true;
        if (!originActive()) return;
        if (!continuation) {
          setContinuation({ source: saveSource, dataset: saveDataset, id: saveId });
          setDraftDataset(saveDataset);
        }
        setSaveRequest(request);
        try { onContinuationDraft(checkpoint); } catch { /* The durable request is already retained. */ }
      }
      const deliver = () => commandAttempt("openings", request, AUTHORING_ATTEMPT_MS);
      const delivery = await startLineSave(saveId, request, () => originActive() ? deliver() : undefined);
      if (!delivery) {
        if (originActive()) {
          setSaveSuperseded(true);
          setDraftError("This save is no longer pending. Open Browse to check for a retained draft.");
          try { onDiscardContinuation(saveCheckpoint()); }
          catch { /* This editor cannot send the stale request. */ }
        }
        return;
      }
      if (!delivery.response) return;
      result = await delivery.response;
      if (!isContinuationSaveReceipt(result, request)) {
        throw new Error("The save confirmation was incomplete. Retry this save.");
      }
      try {
        await settleLineSave(saveDataset, saveId, request.request, true);
        onContinuationSaveSettled(saveCheckpoint(), { accepted: true, originActive: originActive() });
      } catch {
        if (mounted.current) notify("Line saved. The retained continuation could not be cleared.");
        return;
      }
    } catch (error) {
      if (request.dataset && error.code === "other_opening_dataset") {
        if (mounted.current) setDraftError("Return to the original Tempo profile to confirm this save.");
        return;
      }
      const rejected = savePrepared && isContinuationSaveRejection(error);
      if (rejected) {
        try {
          await settleLineSave(saveDataset, saveId, request.request, false);
        } catch {
          if (mounted.current) setDraftError("Could not settle this saved request in the browser. Retry the exact save.");
          return;
        }
        try { onContinuationSaveSettled(saveCheckpoint(), { accepted: false, error: error.message }); }
        catch { if (mounted.current) notify("Save rejected. The parked continuation could not be updated."); }
      }
      if (!originActive()) return;
      setDraftError(savePrepared && !rejected
        ? "The save could not be confirmed. Retry the same save."
        : error.message);
      if (typeof error.replies?.saved === "string" && typeof error.replies?.proposed === "string") {
        setReplyConflict(error.replies);
      }
      if (browserDataset && rejected && saveDestination && error.code === "opening_reply_conflict" && error.replies && error.replies.other_branch == null) {
        void previewRejectedReplacement(request.start_at, originActive);
      }
      return;
    } finally { if (mounted.current) setBusy(false); }
    if (!originActive()) return;
    notify("Line is in your repertoire. New responses enter the next daily queue.");
    if (saveSource === "library") {
      setLastSave({ dataset: request.dataset, repertoire: result.repertoire.id, line: result.id,
        name: request.name, color: request.color });
    }
    if (browserDataset) return;
    if (fromGame) {
      setCreating(false);
      setDraftPaused(false);
    }
    setSavedRevision(revision => revision + 1);
    if (request.destination.kind === "new") loadRepertoires();
    refreshSavedRepertoire(result?.repertoire, request.dataset ?? dataset);
  }

  function refreshSavedRepertoire(scope, expectedDataset) {
    if (expectedDataset && typeof scope?.id === "string" && scope.id && ["white", "black"].includes(scope.color)) {
      list.refresh(repertoireLinesPath(scope, expectedDataset));
    }
  }
  const [contextFailure, setContextFailure] = useState("");
  const [contextAttempt, setContextAttempt] = useState(0);
  const acceptContext = useEffectEvent(context => {
    if (dataset && dataset !== context.dataset) { setLibraryProfileChanged(true); return; }
    setDataset(context.dataset);
    setContextVerified(true);
    setContextFailure("");
  });
  useEffect(() => visibleRead(async signal => {
    setContextVerified(false);
    setContextFailure("");
    try {
      const context = await readViewWithRetry("context", signal);
      if (typeof context?.dataset !== "string" || !context.dataset) throw new Error("Could not check the current Tempo profile.");
      if (!signal.aborted) acceptContext(context);
    } catch (failure) {
      if (!signal.aborted) setContextFailure(failure.message);
    }
  }, undefined, { refreshOnReturn: true }), [contextAttempt]);
  useEffect(() => {
    if (!canUseLibrary || !retainedAnalysis || savedAnalysisCheck || document.hidden) return;
    const { line, after, basis } = savedAnalysisProof;
    function admit(rows) {
      const found = Array.isArray(rows) && !rows.some(row => row.dataset !== line.dataset) &&
        rows.find(row => row.id === line.id && row.dataset === line.dataset &&
          row.repertoire_id === line.repertoire_id && row.color === line.color && row.revision === line.revision &&
          row.start_at === line.start_at && row.route?.fen === line.route.fen &&
          JSON.stringify(row.route.moves) === JSON.stringify(line.route.moves));
      setSavedAnalysisCheck(found ? { line, ready: true } : { line, error: "The saved line changed or is unavailable. Return to saved lines to reopen it." });
    }
    // A just-refreshed first page already provides the addressed authority.
    // For a retained later page use its existing cursor and disclosure basis.
    if (scopedRepertoire?.id === line.repertoire_id && scopedRepertoire.color === line.color) {
      if (!list.disclosureBasis || list.error || list.busy) return;
      if (!after || list.disclosureBasis !== basis) {
        admit(after ? null : list.rows);
        return;
      }
    }
    const query = new URLSearchParams({ disclosure_basis: after ? basis : "" });
    if (after) query.set("after", after);
    return visibleRead(async signal => {
      try {
        const endpoint = repertoireLinesPath({ id: line.repertoire_id, color: line.color }, line.dataset);
        const page = await readListPage(endpoint, query, signal);
        if (signal.aborted || document.hidden) return;
        admit(page?.kind === "page" && page.disclosure_basis && (!after || page.disclosure_basis === basis) ? page.rows : null);
      } catch (failure) {
        if (!signal.aborted && !document.hidden) {
          if (failure.code === "stale_dataset") setLibraryProfileChanged(true);
          setSavedAnalysisCheck({ line, error: failure.message });
        }
      }
    });
  }, [canUseLibrary, retainedAnalysis, savedAnalysisProof, savedAnalysisCheck, scopedRepertoire, list.disclosureBasis, list.rows, list.error, list.busy]);
  useEffect(() => {
    if (!nameRefresh || !canUseLibrary) return;
    const { entry, view } = nameRefresh;
    return visibleRead(async signal => {
      try {
        const current = await readView(repertoirePath(entry) + "?" + new URLSearchParams({ dataset: entry.command.dataset }), signal);
        if (!current) throw new Error("This repertoire is unavailable.");
        applyName(entry, current.example_line, current.name_revision);
        setNameRefreshFailure(null);
      } catch (failure) {
        if (signal.aborted) return;
        if (failure.code === "stale_dataset") {
          setLibraryProfileChanged(true);
          setNameRefresh(null);
        } else if (renameView.current === view) setNameRefreshFailure(entry);
      }
    });
  }, [nameRefresh, canUseLibrary]);
  const lineEditRecovery = usePendingLineEdit(dataset);
  const renameRecovery = usePendingRename(dataset);
  const pendingEdit = lineEditRecovery.entry;
  const pendingRename = renameRecovery.entry;
  const lineEditBlocked = lineEditRecovery.kind !== "empty";
  const renameBlocked = renameRecovery.kind !== "empty";
  const [retryingEdit, setRetryingEdit] = useState(false);
  const [editStatusError, setEditStatusError] = useState("");
  function finishBrowserReplacement(result, entry) {
    if (!entry || (replacementEntry && entry.command.request !== replacementEntry.command.request)) return false;
    void settleBrowserReplacement(entry, true).then(() => {
      if (!mounted.current) return;
      refreshSavedRepertoire(result.repertoire, entry.command.dataset);
      setSavedRevision(revision => revision + 1);
    }).catch(failure => {
      if (mounted.current) setDraftError(failure.message);
    });
    return true;
  }
  function finishRecoveredEdit(result, entry) {
    setLastSave(null);
    if (replacementEntry && finishBrowserReplacement(result, entry)) return;
    const scope = result.repertoire;
    notify(entry.name + (["removed", "branch_trimmed"].includes(result.kind) ? " deleted." : " saved."));
    setOpening(current => {
      if (current?.id === entry.command.line_id || (scope && current?.repertoire_id === scope.id &&
        current?.color === scope.color && ["replace_reply", "remove_reply", "trim_branch"].includes(entry.command.kind))) return null;
      return current;
    });
    refreshSavedRepertoire(scope, entry.command.dataset);
    if (!browserDataset) onSaved();
  }
  async function settleBrowserReplacement(entry, accepted, error) {
    const command = entry?.command;
    if (!browserDataset || !continuationId || command?.dataset !== browserDataset || command.kind !== "replace_reply" || !command.request) return false;
    try { await settleReplacement(browserDataset, continuationId, command.request, accepted); }
    catch { throw new Error(accepted ? "Reply replaced. This browser could not update the retained continuation."
      : "This browser could not clear the rejected reply replacement from the retained continuation."); }
    onBrowserReplacementSettled(continuationDraft({ replacementEntry: entry }), { accepted, error });
    return true;
  }
  const rejectBrowserReplacement = (entry, message) => settleBrowserReplacement(entry, false, message);
  async function showReplacementRejection(problem, entry) {
    let message = problem.message;
    try { await rejectBrowserReplacement(entry, message); }
    catch (failure) { message += " " + failure.message; }
    if (mounted.current) setDraftError(message);
  }
  const checkingEdit = useLineEditStatus(editing || draftComparing || analysisPly !== null ? null : pendingEdit, {
    onSaved: finishRecoveredEdit, onRejected: (problem, entry) => {
      if (replacementEntry?.command.request === entry.command.request) return showReplacementRejection(problem, entry);
      if (mounted.current) setLineEditError(problem.message);
    }, onRead: setEditStatusError,
    onMissing: () => setLineEditError("The save could not be found. Retry the original save."),
  });
  async function retryLineEdit() {
    setRetryingEdit(true);
    setLineEditError("");
    try {
      const result = await deliverLineEdit(pendingEdit);
      if (mounted.current && result.kind !== "pending" && result.kind !== "retained") finishRecoveredEdit(result, pendingEdit);
    } catch (problem) {
      if (mounted.current) setLineEditError(problem.message);
    } finally { if (mounted.current) setRetryingEdit(false); }
  }
  async function retryBrowserReplacement() {
    if (!replacementEntry || busy || dataset !== browserDataset) return;
    const originActive = captureDraftPresentation();
    setBusy(true);
    setDraftError("");
    try {
      const result = await deliverLineEdit(replacementEntry, originActive);
      if (result.kind !== "pending" && result.kind !== "retained") finishBrowserReplacement(result, replacementEntry);
    } catch (problem) {
      if (terminalLineEditRejection(problem)) await showReplacementRejection(problem, replacementEntry);
      else if (mounted.current) setDraftError(problem.message);
    } finally { setBusy(false); }
  }

  function previewReplacement(preview = replacementPreview) {
    const witness = preview?.witness;
    if (!witness || !saveDestination || dataset !== browserDataset || lineEditBlocked) return;
    setEditing({ ...witness, id: witness.line_id, dataset: browserDataset, color: saveDestination.color,
      repertoire_id: saveDestination.id, initialMovement: preview.proposed });
  }

  function retainSavedAnalysis(line) {
    const index = list.rows.findIndex(row => row.id === line.id);
    const pageStart = index >= 0 ? Math.floor(index / 100) * 100 : 0;
    const after = pageStart ? list.rows[pageStart - 1].id : "";
    setSavedAnalysisProof({ line, after, basis: list.disclosureBasis ?? "" });
    setSavedAnalysisCheck({ line, ready: true });
  }

  function openEditor(line) {
    if (!canUseLibrary) return;
    setLastSave(null);
    retainSavedAnalysis(line);
    setConfirmedReply(null);
    cancelSource();
    setEditing(line);
  }
  const { desktop, ref: details } = useBoardDetails(opening?.id ?? drafting);
  const [controlsTarget, setControlsTarget] = useState(null);
  const replayHeading = useRef(null);
  const focusReplay = useRef(false);
  const savedHeading = useRef(null);
  const focusSaved = useRef(false);
  useLayoutEffect(() => {
    if (!focusSaved.current) return;
    focusSaved.current = false;
    savedHeading.current?.focus();
  }, [opening, selectedBook]);
  useLayoutEffect(() => {
    if (!focusReplay.current) return;
    focusReplay.current = false;
    if (!desktop) replayHeading.current?.focus();
  }, [desktop, opening, ply]);
  function savedAnalysisStatus() {
    if (savedAnalysisAuthorized) return null;
    const message = contextFailure || savedAnalysisCheck?.error ||
      (list.error?.code === "opening_answer_withheld" && list.error.message);
    return <section aria-label="Saved line authorization">
      <p role={message ? "alert" : "status"}>{message || "Checking the saved line…"}</p>
      {contextFailure && <button onClick={() => setContextAttempt(value => value + 1)}>Retry profile check</button>}
      {!contextFailure && savedAnalysisCheck?.error && <button onClick={() => { list.load(); setSavedAnalysisCheck(null); }}>Retry saved line</button>}
      <button onClick={() => { setEditing(null); setOpening(null); setAnalysisPly(null); }}>Back to saved lines</button>
    </section>;
  }
  function authorSavedLine(route) {
    if (document.hidden || !savedAnalysisAuthorized) return;
    if (route.savedRef) return onAuthor(route);
    if (!retainedAnalysis) throw new Error("Reopen the saved line to add these branches.");
    const { line, after, basis } = savedAnalysisProof;
    onAuthor({ ...route, savedRef: { kind: "line", dataset: line.dataset,
      repertoire: line.repertoire_id, color: line.color, id: line.id, revision: line.revision, after, basis } });
  }
  if (opening && analysisPly !== null) return <><AnalyzeLine key={opening.id} authorized={savedAnalysisAuthorized}
    line={opening} startPly={analysisPly} sounds={sounds} backLabel="Back to saved line" authored onAuthor={onAuthor && authorSavedLine}
    onBack={() => {
      setAnalysisPly(null);
      if (analysisLineChanged) setOpening(null);
      setAnalysisLineChanged(false);
    }} onEdited={updated => {
      if (updated.repertoire?.id === opening.repertoire_id) setAnalysisLineChanged(true);
      refreshSavedRepertoire(updated.repertoire, updated.dataset);
      setSavedRevision(value => value + 1);
    }} />{savedAnalysisStatus()}</>;
  const replacementConcealed = editing?.initialMovement && studyConcealed;
  if (editing) return <><EditOpening authorized={savedAnalysisAuthorized && !replacementConcealed} line={editing} sounds={sounds} onAuthor={onAuthor && authorSavedLine} onCancel={() => setEditing(null)}
    initialPly={editing.initialMovement ? editing.ply : null} initialMovement={editing.initialMovement}
    saveLabel={editing.initialMovement ? "Confirm reply replacement" : undefined}
    onTerminalRejection={editing.initialMovement ? rejectBrowserReplacement : undefined}
    onDetachedAcceptance={editing.initialMovement ? entry => settleBrowserReplacement(entry, true).catch(() => {
      /* The exact command remains available for recovery if browser storage is unavailable. */
    }) : undefined}
    onAttempt={editing.initialMovement ? async (entry, editorActive) => {
      const presentationActive = captureDraftPresentation();
      if (!presentationActive() || !editorActive()) return false;
      const parked = continuationDraft({ replacementEntry: entry });
      await retainContinuation(parked);
      if (!presentationActive() || !editorActive()) return false;
      setReplacementEntry(entry);
      try { onContinuationDraft(parked); } catch { /* The durable handoff is already retained. */ }
    } : undefined}
    onReload={() => {
      setEditing(null);
      setOpening(null);

      refreshSavedRepertoire({ id: editing.repertoire_id, color: editing.color }, editing.dataset);
    }}
    onSaved={(updated, entry) => {
      setLastSave(null);
      setEditing(null);
      if (editing.initialMovement) {
        finishBrowserReplacement(updated, entry);
        return;
      }
      notify(updated.name + " saved.");
      setEditing(null);
      if (entry.command.kind === "replace_reply" && editing.route.fen === initial.fen) {
        const moves = [...editing.route.moves.slice(0, entry.command.ply), entry.command.movement];
        setConfirmedReply({ dataset: entry.command.dataset, route: { fen: editing.route.fen, moves },
          book: updated.repertoire });
      }
      setOpening(updated.route ? updated : null);
      if (updated.route) setPly(updated.route.moves.length);
      refreshSavedRepertoire(updated.repertoire, entry.command.dataset);
      setSavedRevision(revision => revision + 1);
      onSaved();
    }} />{replacementConcealed && <p role="status">Study must authorize this replacement.{" "}
      <button onClick={() => setEditing(null)}>Back to draft</button></p>}{savedAnalysisStatus()}</>;
  const hasBoard = Boolean(opening || drafting);
  const showGameDraft = gameDraft && drafting;
  function browseRepertoire(entry) {
    if (entry && !canUseLibrary) return;
    setConfirmedReply(null);
    cancelSource();
    setOpening(null);
    setDraftPaused(creating);
    renameView.current += 1;
    setRename(null);
    dismiss(renameToast.current);
    setRenameError("");
    setNameRefreshFailure(null);
    setSelectedRepertoire(entry ? { ...entry, dataset, key: repertoireKey(entry) } : null);
  }
  const trimmedRename = trimmedRepertoireName(rename?.name ?? "");
  const renameTooLong = !/^.{0,160}$/su.test(trimmedRename);

  function beginRename(entry) {
    if (!canUseLibrary) return;
    dismiss(renameToast.current);
    setRenameError("");
    setRename({ entry, dataset, name: entry.example_line });
  }
  async function saveRepertoireName(event) {
    event.preventDefault();
    if (!canUseLibrary || rename.dataset !== dataset || renameBusy || renameBlocked || !trimmedRename || renameTooLong) return;
    const { id, color, name_revision } = rename.entry;
    await sendRename({
      id, color, command: {
        dataset: rename.dataset, request: crypto.randomUUID().replaceAll("-", ""), revision: name_revision, name: trimmedRename,
      },
    });
  }
  function applyName(entry, name, revision) {
    if (entry.command.dataset !== dataset) return;
    updateName(entry, name, revision);
    setSelectedRepertoire(current => current?.key === repertoireKey(entry) && current.name_revision <= revision
      ? { ...current, example_line: name, name_revision: revision } : current);
  }
  function refreshName(entry, view = renameView.current) {
    setNameRefreshFailure(null);
    setNameRefresh({ entry, view });
  }
  async function sendRename(entry, retry = false) {
    if (!canUseLibrary || entry.command.dataset !== dataset) return;
    setRenameBusy(true);
    setRenameError("");
    const view = renameView.current;
    const stillInView = () => mounted.current && renameView.current === view;
    const matches = form => form && repertoireKey(form.entry) === repertoireKey(entry);
    try {
      const result = await deliverRename(entry);
      if (result.status === "changed") {
        applyName(entry, result.name, result.revision);
        if (stillInView()) {
          setRename(form => matches(form) ? { ...form, entry: {
            ...form.entry, example_line: result.name, name_revision: result.revision,
          } } : form);
          setRenameError(matches(rename)
            ? `This repertoire is now named “${result.name}”. Review the name and save again.`
            : `The pending rename expired. This repertoire is now named “${result.name}”.`);
        }
      } else if (result.status === "saved") {
        if (retry) refreshName(entry, view);
        else applyName(entry, result.name, result.revision);
        if (stillInView()) {
          setRename(form => matches(form) ? null : form);
          renameToast.current = notify(retry
            ? `Rename confirmed for “${result.name}”.`
            : `Repertoire renamed to “${result.name}”.`);
        }
      } else if (stillInView()) {
        setRenameError(result.status === "invalid"
          ? "Enter a name of 1–160 characters."
          : "This repertoire is unavailable. Reopen Openings and try again.");
      }
    } catch (problem) {
      if (problem.code === "stale_dataset") setLibraryProfileChanged(true);
      if (stillInView()) setRenameError(problem.message);
    } finally {
      setRenameBusy(false);
    }
  }
  const renameForm = rename && <form className="repertoire-rename" onSubmit={saveRepertoireName}>
    <label>Repertoire name<input autoFocus required readOnly={renameBusy || renameBlocked}
      aria-invalid={renameTooLong || undefined} aria-describedby={renameTooLong ? "repertoire-name-length" : undefined}
      value={rename.name} onChange={e => setRename({ ...rename, name: e.target.value })} /></label>
    {renameTooLong && <p id="repertoire-name-length" role="alert" className="error">Enter a name of 1–160 characters.</p>}
    <div className="controls">
      <button className="primary" disabled={renameBusy || renameBlocked || !canUseLibrary || !trimmedRename || renameTooLong}>Save name</button>
      <button type="button" disabled={renameBusy} onClick={() => setRename(null)}>Cancel rename</button>
    </div>
  </form>;
  function studyRepertoire(book) {
    onStudyOpening({ dataset, repertoire: book.id, color: book.color, name: book.example_line });
  }
  function practiceStart(line) {
    const prefix = scopedRepertoire?.prefix;
    if (!prefix || line.route.fen !== initial.fen || !prefix.every((move, i) => line.route.moves[i] === move)) return null;
    const index = prefix.length + (prefix.length % 2 === (line.color === "white" ? 0 : 1) ? 0 : 1);
    return index < line.route.moves.length ? index : null;
  }
  function studyLine(line, practiceAt) {
    onStudyOpening({ dataset, repertoire: line.repertoire_id, color: line.color, line: line.id, name: line.name, route: line.route, practiceAt });
  }
  const savedLines = <section aria-label={selectedBook ? "Saved repertoire lines" : "Repertoires"} className="saved-repertoire-lines">
    {catalogChanged && <p role="status">The Tempo profile changed. Reopen Openings to use the active repertoire library.</p>}
    {contextFailure && <p role="alert">{contextFailure}{" "}
      <button onClick={() => setContextAttempt(attempt => attempt + 1)}>Retry profile check</button></p>}
    {canUseLibrary && <>
    {renameError && <p className="error" role="alert">{renameError}</p>}
    {canUseLibrary && nameRefreshFailure && <p className="error" role="alert">Could not refresh the current repertoire name.{" "}
      <button onClick={() => refreshName(nameRefreshFailure)}>Retry name refresh</button></p>}
    {renameRecovery.kind === "unavailable" && <p role="alert" className="error">Repertoire rename recovery is unavailable.{" "}
      <button onClick={checkRenameRecovery}>Check rename recovery again</button></p>}
    {renameRecovery.kind === "cleanup" && <p role="alert" className="error">Could not clear the saved rename recovery entry.{" "}
      <button onClick={() => retryRenameCleanup(dataset)}>Retry rename cleanup</button></p>}
    {pendingRename && <p role="status">Rename confirmation pending for “{pendingRename.command.name}”.{" "}
      <button disabled={renameBusy || !canUseLibrary} onClick={() => sendRename(pendingRename, true)}>Retry rename</button></p>}
    {lineEditRecovery.kind === "unavailable" && <p role="alert" className="error">Saved line edit recovery is unavailable.{" "}
      <button onClick={checkLineEditRecovery}>Check line edit recovery again</button></p>}
    {lineEditRecovery.kind === "cleanup" && <p role="alert" className="error">Could not clear the saved line edit recovery entry.{" "}
      <button onClick={() => retryLineEditCleanup(dataset)}>Retry line edit cleanup</button></p>}
    {pendingEdit && !replacementEntry && <p role="status">{checkingEdit
      ? (editStatusError ? "Could not check this save yet. Tempo will retry." : `Saving ${pendingEdit.name}…`)
      : <>Save confirmation pending for {pendingEdit.name}.{" "}
        <button disabled={retryingEdit} onClick={retryLineEdit}>Retry save</button></>}</p>}
    {selectedBook ? <>
      <div className="controls">
        <button onClick={() => browseRepertoire(null)}>All repertoires</button>
        {onStudyOpening && <button disabled={!canUseLibrary} onClick={() => studyRepertoire(selectedBook)}>Study repertoire</button>}
        {!rename && <button disabled={renameBusy || renameBlocked || !canUseLibrary} onClick={() => beginRename(selectedBook)}>Rename</button>}
      </div>
      <h2>{selectedBook.example_line} <small>{selectedBook.color === "white" ? "White" : "Black"}</small></h2>
      {renameForm}
      <h3 tabIndex={-1} ref={savedHeading}>Saved lines</h3>
      {scopedRepertoire?.prefix && <p>Choose a saved line for an ungraded walkthrough from this position. Only lines with the same opening moves offer this action.</p>}
      <TempoDataTable key={choiceKey(selectedBook)} label="Saved repertoire lines" rows={list.rows}
        rowKey={line => line.id} maxRows={20} sortable columnOrder={["name", "moves", "actions"]}
        columns={{
          name: { label: "Line name", compare: (a, b) => a.name.localeCompare(b.name),
            render: line => <button type="button" aria-pressed={opening?.id === line.id} onClick={() => {
              cancelSource();
              focusReplay.current = opening?.id !== line.id;
              setOpening(line);
              setPly(0);
            }}>{line.name}</button> },
          moves: { label: "Moves", render: line => <LinePreview route={line.route} /> },
          actions: { label: "Actions", render: line => <div className="repertoire-actions">
            {onStudyOpening && practiceStart(line) != null && <button type="button" className="primary"
              onClick={() => studyLine(line, practiceStart(line))}>Guided walkthrough from here</button>}
            {onStudyOpening && <button type="button" disabled={!canUseLibrary}
              aria-label={"Study line " + line.name} className="study-link" onClick={() => studyLine(line)}>Study line</button>}
            {onSparLine && line.route.fen === initial.fen && line.route.moves.length > 0 && line.route.moves.length <= 64 &&
              <button type="button" disabled={!canUseLibrary} onClick={() => onSparLine({
                dataset, repertoire: line.repertoire_id, color: line.color, moves: line.route.moves, name: line.name,
              })}>Play this line vs computer</button>}
            <button type="button" disabled={lineEditBlocked}
            aria-label={"Edit line " + line.name} onClick={() => openEditor(line)}>Edit line</button></div> },
        }} />
      <More list={list} />
    </> : <>
      <h2>Repertoires</h2>
      {sideFilter && <p>Showing openings for {sideFilter === "white" ? "White" : "Black"}.{" "}
        <button onClick={() => setSideFilter(undefined)}>Show both sides</button></p>}
      {rename && <p>Renaming {rename.entry.example_line} ({rename.entry.color})</p>}
      {renameForm}
      <TempoDataTable label="Repertoires" rows={repertoires} rowKey={choiceKey} maxRows={20} sortable
        columnOrder={["name", "color", "actions"]} columns={{
          name: { label: "Repertoire", compare: (a, b) => a.example_line.localeCompare(b.example_line),
            render: entry => <strong>{entry.example_line}</strong> },
          color: { label: "Practice side", compare: (a, b) => a.color.localeCompare(b.color),
            render: entry => entry.color === "white" ? "White" : "Black" },
          actions: { label: "Actions", render: entry => <div className="repertoire-actions">
            <button type="button" disabled={!canUseLibrary} aria-label={"View saved lines in " + entry.example_line + " (" + entry.color + ")"}
              onClick={() => browseRepertoire(entry)}>View saved lines</button>
            {onStudyOpening && <button type="button" disabled={!canUseLibrary}
              aria-label={"Study repertoire " + entry.example_line + " (" + entry.color + ")"}
              className="study-link" onClick={() => studyRepertoire(entry)}>Study repertoire</button>}
            {(!rename || choiceKey(rename.entry) !== choiceKey(entry)) && <button type="button"
              disabled={renameBusy || renameBlocked || !canUseLibrary}
              aria-label={"Rename " + entry.example_line + " (" + entry.color + ")"}
              onClick={() => beginRename(entry)}>Rename</button>}
          </div> },
        }} />
      {canUseLibrary && repertoireFailure && <p className="error" role="alert">{repertoireFailure.message}</p>}
      {canUseLibrary && (moreRepertoires || repertoireFailure) && <button disabled={loadingRepertoires}
        onClick={() => loadRepertoires(repertoireFailure?.append ?? true)}>
        {repertoireFailure ? "Retry loading repertoires" : "Load more repertoires"}</button>}
    </>}
    {creating && draftPaused && !opening && <button onClick={() => {
      setOpening(null);
      setDraftPaused(false);
    }}>Resume line draft</button>}
    {!creating && !opening && <button onClick={() => {
      cancelSource();
      setOpening(null);
      setLastSave(null);
      setCreating(true);
      setDraftBranch(null);

      resetDraft(initial);
      setContinuation(null);
      setDraftDataset(null);
      setStartingText("");
      setName("");
      setDraftError("");
      setDestination(selectedBook ?? "new");
      setColor(selectedBook?.color ?? sideFilter ?? "white");
      setSideFilter(undefined);
    }}>{selectedBook ? "Add a line" : "Create a line"}</button>}
    </>}
  </section>;
  async function discardBrowserDraft() {
    try { await settleLineSave(browserDataset, continuationId, null, true); }
    catch { setDraftError("Could not clear the retained continuation. Try again."); return; }
    if (mounted.current) onBackToBoard();
  }

  async function detachGameDraft(signal) {
    if (!gameDraft && !libraryDraft) return true;
    const originActive = captureDraftPresentation();
    try {
      await settleLineSave(continuationDataset, continuationId, null, true);
      onDiscardContinuation(continuationDraft());
    } catch {
      if (originActive()) setDraftError("Could not clear the retained draft. Try again.");
      return false;
    }
    if (!originActive() || signal?.aborted) return false;
    setContinuation(null);
    return true;
  }

  const draftControls = <div className="controls">
    <button disabled={busy || holdDraft || draft.moves.length <= draft.start_at} onClick={() => resetDraft({ ...draft, moves: draft.moves.slice(0, -1) })}>Undo</button>
    {!browserDataset && <button disabled={busy || holdDraft} onClick={async () => {
      if (!await detachGameDraft()) return;
      setDraftBranch(null); resetDraft(initial); setDraftDataset(null); setDestination(fromGame ? null : "new");
    }}>Start over</button>}
    <span>{showGameDraft && draft.moves.length ? `Line through ${game.moveNumber() - Number(game.turn() === "w")}${game.turn() === "w" ? "..." : "."}${game.history().at(-1)}` :
      `${draft.moves.length - draft.start_at} continuation plies`}</span>
  </div>;
  const reviewReply = canShowDestination && browserDataset && drafting && !holdDraft &&
    (replacementPreview || fromGame?.possibleReplacement && saveDestination && !replacementSaved);
  return <section aria-label="Openings"><h1>{browserDataset ? "Save analysis line" : "Openings"}</h1>
    {lastSave && lastSave.dataset === dataset && !creating && !opening && onStudyOpening && canUseLibrary &&
      <p>Saved {lastSave.name}. <button type="button" className="primary" onClick={() => onStudyOpening(lastSave)}>Study saved line</button></p>}
    {browserDataset && <button type="button" disabled={busy || holdDraft} onClick={onBackToBoard}>Back to analysis</button>}
    {((libraryDraft && !savedBranchVisible) || studyConcealed) && canUseDraftProfile && <section aria-label="Retained library draft">
      <p role="status">{!savedProof.authorized ? "The saved line must be available before displaying this draft."
        : studyConcealed ? analysisRef ? "Study must authorize this draft before it can be displayed."
        : "This older draft needs a fresh check with no blind Study exercise active."
        : "The saved starting position must be available before displaying this draft."}</p>
      {savedProof.retry && <button onClick={savedProof.retry}>Retry saved line</button>}
      {studyConcealed && studyProof.retry && <button onClick={studyProof.retry}>Retry Study authorization</button>}
      {saveRequest ? <button type="button" disabled={busy || saveSuperseded} onClick={save}>Retry save</button>
        : !browserDataset && <button type="button" disabled={busy} onClick={async () => {
          if (!await detachGameDraft()) return;
          setDraftBranch(null);
          setDraftDataset(null);
          setCreating(false);
        }}>Discard line draft</button>}
      {!studyConcealed && draftError && <p role="alert">{draftError}</p>}
    </section>}
    {reviewReply && <section aria-label="Replace saved reply">
      <h2>Replace the saved reply</h2>
      <p>Review which variations will change, then confirm the replacement.</p>
      {conflictChoices()}
      <button className="primary" type="button" disabled={lineEditBlocked || busy || checkingReplacement || dataset !== browserDataset}
        onClick={replacementPreview ? () => previewReplacement() : checkReplacement}>
        Review reply replacement
      </button>
    </section>}
    {creating && !draftPaused && !opening && !savedBranchVisible && <p role="status">
      This draft needs its saved starting line. Reopen that line to continue, or <button type="button"
        onClick={() => { setDraftBranch(null); resetDraft(initial); setCreating(false); }}>Discard line draft</button>.
    </p>}
    {onContinueReply && !opening && !drafting && canUseLibrary && confirmedReply?.dataset === dataset && <button className="primary" type="button"
      onClick={() => onContinueReply(confirmedReply)}>Continue from the saved reply</button>}
    {draftProfileChanged && <p role="alert">This draft belongs to another Tempo profile.</p>}
    <div className={hasBoard ? "split openings-layout" + (opening ? " opening-replay" : "") : undefined}>
      <div className="openings-board" hidden={!hasBoard} inert={draftComparing || undefined}>
        {opening ? <>{!desktop && <>
          <button onClick={() => {
            focusSaved.current = true;
            setDraftPaused(creating);
            setOpening(null);
          }}>Back to saved lines</button>
          <h2 tabIndex={-1} ref={replayHeading}>{opening.name}</h2>
        </>}
          <Replay sounds={sounds} route={opening.route} color={opening.color} ply={ply} onPly={setPly}
            threatScope={JSON.stringify([opening.dataset, opening.id])}
            controlsTarget={controlsTarget}>
            <div className="controls">
              {onStudyOpening && <button disabled={!canUseLibrary} onClick={() => studyLine(opening)}>Study line</button>}
              <button className="primary" disabled={lineEditBlocked} onClick={() => openEditor(opening)}>Edit line</button>
              <button type="button" onClick={() => { retainSavedAnalysis(opening); setAnalysisPly(ply); }}>Analyze position</button>
              {creating ? <button onClick={() => {
                setOpening(null);
                setDraftPaused(false);
              }}>Resume line draft</button> : <>
                <button onClick={() => addLine(opening)}>Add a line</button>
                <button onClick={() => addLine(opening, ply)}>Branch here</button>
              </>}
            </div>
          </Replay>
        </> : drafting && <WorkspaceBoard game={game} orientation={color} learnerColor={color} identity="opening-editor"
          threatScope={continuationId ?? "draft"} analysis={draftAnalysis} history={draftHistory}
          ply={draftPly} seek={setDraftCursor} onRejectedMove={() => sounds.play("illegal")}
          onMove={canExtendDraft ? appendMove : undefined} />}
      </div>
      <div className="openings-details" ref={details} tabIndex={desktop && hasBoard ? 0 : undefined}
        role="region" aria-label="Opening details">
        {desktop && opening && <h2 tabIndex={-1} ref={replayHeading}>{opening.name}</h2>}
        {replacementEntry && <p role="status">Reply replacement confirmation is pending.{" "}
          {checkingEdit ? "Checking the original save…" : <button type="button"
            disabled={busy || dataset !== browserDataset} onClick={retryBrowserReplacement}>Resume reply replacement</button>}
          {editStatusError && <span>{editStatusError}</span>}
        </p>}
        {drafting && (gameDraft || studyDraft) && <h2 className="opening-draft-heading" tabIndex={-1} ref={draftHeading}>
          {studyDraft ? "New line from Study" : uncoveredReply ? `New line after ${uncoveredReply}` : "New line from game"}
        </h2>}
        <div className="openings-controls" hidden={!hasBoard}>
          <div ref={setControlsTarget} />
          {drafting && <div inert={draftComparing || undefined}>{draftControls}</div>}
          {drafting && draftPly < draft.start_at && <p role="status">Return to the starting position to continue editing this line.</p>}
          {(showGameDraft || drafting && replacementSaved) && Boolean(dataset) && optionalDraftEnabled && !showDraftAnalysis &&
            <StockfishContinuation key={draftToolAddress.key} board={game} onUseLine={moves => useAnalyzedDraft([...shownDraft.moves, ...moves])} />}
          {drafting && canUseDraftProfile && !busy && !holdDraft && !draftComparing &&
            <button type="button" aria-expanded={showDraftAnalysis} onClick={() => setShowDraftAnalysis(value => !value)}>{showDraftAnalysis ? "Hide analysis" : "Analyze position"}</button>}
          {creating && !draftPaused && !selectedLine && showDraftAnalysis && <WorkspaceTools
            game={draftGame} analysis={draftAnalysis} book={saveDestination} visible={optionalDraftEnabled}
            dataset={dataset} practiceColor={color} onMove={appendMove}
            comparison={Boolean(saveDestination && dataset && !catalogChanged)}
            onEditing={setDraftComparing} onEdited={updated => {
              refreshSavedRepertoire(updated.repertoire, updated.dataset ?? dataset);
              setSavedRevision(value => value + 1);
            }}
            renderEditor={(target, handlers) => renderComparisonEditor(target, { ...handlers, sounds,
              onAuthor: onAuthor && (route => {
                if (continuation || draft.moves.length || draft.variations?.length || name || startingText) {
                  throw new Error("Save or discard this line draft before adding analysis branches from another position.");
                }
                onAuthor(route);
              }),
            })} />}
          {pgnImport}
          {drafting && draft.variations?.length > 0 && <section aria-label="Draft branches" inert={draftComparing || undefined}>
            <p>{draft.variations.length + 1} branches will be saved to the repertoire.</p>
            {draft.variations.map((_, index) => <button key={index} type="button" disabled={busy || holdDraft || !canUseDraftProfile}
              onClick={() => showAlternative(index)}>
              View alternative {index + 1}</button>)}
            <button type="button" disabled={busy || holdDraft || !canUseDraftProfile} onClick={() =>
              keepWithout(0)}>Remove displayed branch from draft</button>
          </section>}
          {drafting && <form onSubmit={save} inert={draftComparing || undefined}>
            <label>Repertoire<select required disabled={busy || holdDraft || !canUseDraftProfile}
              value={saveDestination ? choiceKey(saveDestination) : destination ?? ""} onChange={(e) => {
              if (!canUseDraftProfile) return;
              const next = e.target.value;
              const entry = choices.find((item) => choiceKey(item) === next);
              setReplyConflict(null);
              setReplacementPreview(null);
              setDraftError("");
              setDestination(next === "new" ? "new" : entry ?? null);
            }}>
              <option value="" disabled>Choose a repertoire</option>
              {choices.map((entry) => <option key={choiceKey(entry)} value={choiceKey(entry)}>{entry.example_line} ({entry.color})</option>)}
              <option value="new">New repertoire</option>
            </select></label>
            {canUseDraftProfile && repertoireFailure && <p className="error" role="alert">{repertoireFailure.message}</p>}
            {canUseDraftProfile && (moreRepertoires || repertoireFailure) && <button type="button" disabled={loadingRepertoires}
              onClick={() => loadRepertoires(repertoireFailure?.append ?? true)}>
              {repertoireFailure ? "Retry loading repertoires" : "Load more repertoires"}
            </button>}
            <label>{saveDestination ? "Line name (required)" : "Opening name (required)"}
              <input required maxLength={lineNameLimit} disabled={busy || holdDraft} value={displayedName} onInput={(e) => setName(e.target.value)} />
            </label>
            <label>Practice color<select disabled={Boolean(saveDestination) || holdDraft || busy} value={color} onChange={(e) => setColor(e.target.value)}>
              <option value="white">White</option><option value="black">Black</option>
            </select></label>
            {saveDestination ? <p>This repertoire is for {color === "black" ? "Black" : "White"}. Choose New repertoire to change sides.</p>
              : <p>You’ll practise {color === "black" ? "Black’s" : "White’s"} moves. Include both players’ moves in the line.</p>}
            {canShowDestination && saveDestination && !reviewReply && <p>Add this line to <strong>{saveDestination.example_line}</strong>. Existing replies stay as they are.</p>}
            {draft.moves.length <= draft.start_at && <p>{showGameDraft
              ? "Play your reply on the board or ask Stockfish for suggestions."
              : "Play a move on the board or use moves from a PGN to start the line."}</p>}
            {replacementSaved && <p role="status">Reply replaced. Continue on the board or use Stockfish to find the next move.</p>}
            {!saveSuperseded && <button className={reviewReply ? undefined : "primary"} disabled={busy || !destination || !canUseDraftProfile || (Boolean(saveDestination) && !canUseLibrary) ||
              draft.moves.length <= draft.start_at || Boolean(browserDataset && replacementEntry)}>
              {saveRequest && !busy ? "Retry save" : replacementSaved ? "Save continuation" : saveDestination ? "Add line" : "Save opening"}
            </button>}
            <button type="button" disabled={busy || holdDraft} onClick={async () => {
              if (browserDataset) { void discardBrowserDraft(); return; }
              if (!await detachGameDraft()) return;
              cancelSource();
              setDraftDataset(null);
              setDraftBranch(null);
              setCreating(false);
              setDraftPaused(false);
              setStartingText("");
              setDraftError("");
              setReplyConflict(null);
            }}>Discard line draft</button>
          </form>}
          {drafting && <>
            {canShowDestination && !reviewReply && conflictChoices()}

            {!browserDataset && !holdDraft && !draftComparing && <details open className="opening-import">
              <summary>Paste or upload PGN, or paste FEN</summary>
              <PgnPicker label="Upload opening PGN" disabled={busy || holdDraft} scope={dataset} onChoose={changeStartingText} onAll={loadCollection}>
              <textarea aria-label="Opening PGN or FEN" value={startingText} onChange={(e) => changeStartingText(e.target.value)} />
              </PgnPicker>
              <button disabled={!startingText.trim()} onClick={() => chooseStart()}>Load position</button>
              <button disabled={!startingText.trim()} onClick={() => chooseStart(true)}>Use these moves as the line</button>
            </details>}
            {draftError && <p className="error" role="alert">{draftError}</p>}
          </>}
        </div>
        <div inert={draftComparing || undefined}>{savedLines}</div>
        {canUseLibrary && lineEditError && <p className="error" role="alert">{lineEditError}</p>}
      </div>
    </div>
  </section>;
}

const tacticBacklogs = [
  { source: "captured", label: "Captured" },
  { source: "games", label: "From your games" },
];

export function Tactics({ onCapture, openGame, openOpportunity, sounds, captured, overlayOpen, libraryJump, onLibraryJump,
  playbackDelayMs, onBacklogStudy, onAuthor, showLichessAnalysis, onEditCard, gamePuzzleJump, onGamePuzzleJump }) {
  const [page, setPage] = useState(gamePuzzleJump ? "games" : "dashboard");
  const [gameTab, setGameTab] = useState("puzzles");
  const libraryButton = useRef(null);
  const openingCapture = Boolean(libraryJump && captured?.id === libraryJump.id);
  const visiblePage = openingCapture ? libraryJump.tab : page;
  const backlog = tacticBacklogs.find(item => item.source === visiblePage && (visiblePage !== "games" || gameTab === "study"));
  useEffect(() => {
    if (!backlog || !onBacklogStudy) return;
    onBacklogStudy(backlog.source);
    return () => onBacklogStudy(null);
  }, [backlog, onBacklogStudy]);
  useLayoutEffect(() => {
    if (!openingCapture) return;
    setPage(libraryJump.tab);
    if (libraryJump.tab === "library") libraryButton.current?.focus();
    onLibraryJump(null);
  }, [openingCapture, libraryJump, onLibraryJump]);
  return <section aria-label="Tactics">
    <h1>Tactics</h1>
    <nav className="section-nav" aria-label="Tactics">
      <button aria-pressed={visiblePage === "dashboard"} onClick={() => setPage("dashboard")}>Dashboard</button>
      <button aria-pressed={visiblePage === "packs"} onClick={() => setPage("packs")}>Packs</button>
      {tacticBacklogs.map(({ source, label }) =>
        <button key={source} aria-pressed={visiblePage === source} onClick={() => setPage(source)}>{label}</button>)}
      <button ref={libraryButton} aria-pressed={visiblePage === "library"} onClick={() => setPage("library")}>Puzzle library</button>
    </nav>
    {visiblePage === "dashboard" && <GamePuzzles dashboard sounds={sounds} openGame={openGame}
      openOpportunity={openOpportunity} overlayOpen={overlayOpen} />}
    {visiblePage === "packs" && <TacticPacks onCapture={onCapture} sounds={sounds} overlayOpen={overlayOpen} />}
    {visiblePage === "library" && <>
      <p>Preview puzzles here. To solve a puzzle you saved, choose Captured.</p>
      <TacticLibrary sounds={sounds} captured={captured} />
    </>}
    {visiblePage === "games" && <>
      <div className="controls view-switch" role="group" aria-label="Game tactics view">
        <button aria-pressed={gameTab === "puzzles"} onClick={() => setGameTab("puzzles")}>Puzzles</button>
        <button aria-pressed={gameTab === "study"} onClick={() => setGameTab("study")}>Scheduled Study</button>
      </div>
      <p>Puzzles lets you practise now. Scheduled Study follows your review dates.</p>
      {gameTab === "puzzles" && <GamePuzzles sounds={sounds} openGame={openGame} overlayOpen={overlayOpen}
        startAt={gamePuzzleJump} onJumpSettled={settled => onGamePuzzleJump?.(current => current === settled ? null : current)} />}
    </>}
    {backlog && <Study onCapture={onCapture} key={backlog.source} onAuthor={onAuthor} tacticBacklog={backlog} sounds={sounds} overlayOpen={overlayOpen}
      playbackDelayMs={playbackDelayMs} showLichessAnalysis={showLichessAnalysis}
      onOpenGame={openGame} onEditCard={onEditCard} />}
  </section>;
}

function TacticLibrary({ sounds, captured }) {
  const list = useList("tactics");
  const [selected, setSelected] = useState(captured?.id);
  const [extra, setExtra] = useState(null);
  const listed = list.rows.find(row => row.id === selected);
  const lookup = selected && !listed && list.disclosureBasis && list.more ? selected : null;
  const detail = listed ?? (lookup && extra?.id === lookup &&
    (extra.disclosure_basis ?? "clear") === list.disclosureBasis ? extra : null);
  const problem = detail && !detail.withheld ? detail : null;
  useEffect(() => {
    setExtra(null);
    if (!lookup) return;
    const subscription = visibleOpeningReport(async signal => {
      try {
        const rows = await readViewWithRetry("tactics?" + new URLSearchParams({ selected: lookup }), signal, "tactics/selected");
        if (!signal.aborted) setExtra(rows.find(row => row.id === lookup) ?? null);
      } catch {
        if (!signal.aborted) setExtra({ id: lookup, disclosure_basis: list.disclosureBasis, unavailable: true, withheld: true });
      }
    }, 5000, () => setExtra(null));
    return subscription.stop;
  }, [lookup, list.disclosureBasis]);
  const { desktop, ref: details } = useBoardDetails(problem?.id);
  const [controlsTarget, setControlsTarget] = useState(null);
  const [ply, setPly] = useState(0);
  const load = list.load;
  const lastCapture = useRef(captured);
  useEffect(() => {
    if (!captured || lastCapture.current === captured) return;
    lastCapture.current = captured;
    setSelected(captured.id);
    setPly(0);
    void load();
  }, [captured, load]);

  return <section aria-label="Puzzle library">
    <div className={problem ? "split" : "split list-only"}>
      <div>{problem && <>
        {!desktop && <h2>{problem.name}</h2>}
        <Replay sounds={sounds} route={problem.route} color={position(problem.route, 0).turn() === "w" ? "white" : "black"} ply={ply} onPly={setPly}
          threatScope={problem.id}
          controlsTarget={controlsTarget}>
          {problem.source_url && <a href={problem.source_url} target="_blank" rel="noreferrer">
            {problem.source_url.startsWith("https://lichess.org/") ? "Open on Lichess" : "Open on Chess.com"}
          </a>}
        </Replay>
      </>}</div>
      <div ref={details} tabIndex={desktop ? 0 : undefined} role="region" aria-label="Puzzle details">
        {desktop && problem && <h2>{problem.name}</h2>}
        {problem && <div ref={setControlsTarget} />}
        <h2>Puzzle library</h2>
        {detail?.withheld && <p role="status">{detail.unavailable ? "Puzzle preview unavailable." :
          "Finish the active Study exercise to see this puzzle."}</p>}
        {!list.rows.length && !list.busy && !list.error && <p>No puzzles saved yet.</p>}
        <TempoDataTable label="Saved puzzles" rows={list.rows} rowKey={row => row.id} maxRows={20}
          sortable columnOrder={["name"]} columns={{
            name: { label: "Puzzle name", compare: (a, b) => (a.name ?? "").localeCompare(b.name ?? ""),
              render: row => <button type="button" aria-pressed={problem?.id === row.id}
                onClick={() => { setSelected(row.id); setPly(0); }}>{row.withheld ? "Hidden during Study" : row.name}</button> },
          }} />
        <More list={list} />
      </div>
    </div>
  </section>;
}
