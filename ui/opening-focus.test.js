import assert from "node:assert/strict";
import { readFile } from "node:fs/promises";
import { createRequire } from "node:module";
import { test } from "node:test";
import { fileURLToPath } from "node:url";
import { build } from "esbuild";
import { Chess } from "chess.js";
import { parseHTML } from "linkedom";
import { act, createElement } from "react";
import { createRoot } from "react-dom/client";
import { installBoardGeometry, playBoardMove } from "./board-fixture.js";

const scopePath = "/api/study/opening-focus";
const journalKey = "tempo.opening-focus:original";
const repertoire = { id: "italian", color: "white", example_line: "Italian", name_revision: 1 };
const firstDay = "2026-12-01";
const laterDay = "2026-12-02";

test("mounted Opening study settles the original start before starting a different selection", async t => {
  const dir = fileURLToPath(new URL("./src", import.meta.url));
  const source = await readFile(new URL("./src/main.jsx", import.meta.url), "utf8");
  const { outputFiles: [bundle] } = await build({
    absWorkingDir: dir,
    stdin: { contents: source.slice(0, source.indexOf('\nconst root = document.getElementById("root")')) +
      "\nexport { App, Notifications };", resolveDir: dir, loader: "jsx" },
    bundle: true, platform: "node", format: "cjs", external: ["react", "react-dom"],
    loader: { ".css": "empty" }, write: false,
  });
  for (const scenario of [
    { label: "lost repertoire reply reuses its command", blocked: true, retained: true, destination: "this repertoire", lostWiden: true },
    { label: "Retry never overwrites a newer Start", retained: true, destination: "this repertoire",
      blocked: true, lostBoth: true, newerStart: true },
    { label: "Daily replays a malformed accepted Stop", retained: true, destination: "Daily Study", blocked: false, malformedStop: true },
    ...["Daily Study", "this repertoire"].flatMap(destination => [false, true].map(peer => ({
      label: destination + " retries the same command after two lost replies, peer " + peer,
      destination, retained: true, blocked: true, lostBoth: true, peer,
    }))),
    { label: "Daily preserves a replacement focus", blocked: true, retained: true, destination: "Daily Study", replacedFocus: true },
    { label: "Repertoire preserves a replacement focus", blocked: true, retained: true, destination: "this repertoire", replacedFocus: true },
    ...["Daily Study", "this repertoire"].map(destination => ({
      label: destination + " retries only guarded Next despite status outage",
      destination, blocked: false, retained: true, outage: true,
    })),
    ...["Daily Study", "this repertoire"].flatMap(destination => ["Italian", "Renamed", undefined].map(title => ({
      label: destination + " keeps guarded retry through stale status with title " + title,
      destination, blocked: true, retained: true, stalePoll: true, title,
    }))),
    ...["Daily Study", "this repertoire"].flatMap(destination => [true, false].map(blocked => ({
      label: "retained " + (blocked ? "blocked" : "completed") + " line to " + destination,
      destination, blocked, retained: true,
    }))),
    ...[true, false].map(parked => ({
      label: "Browse practises only a matching saved prefix with parked branch " + parked,
      fromBoard: true, practice: true, parked, name: "Italian",
    })),
    ...["Italian", "Renamed", undefined].map(name => ({
      label: "local rehearsal from move two with title " + String(name), practice: true, names: [name],
    })),
    { label: "retained Black focus drills its exact line despite a general White session", retained: true },
    ...["Italian", "Renamed", undefined].flatMap(name => ["review", "learn"].map(position => ({
      label: "position " + position + " resolves across pages with title " + String(name), position, name,
    }))),
    ...["review", "learn"].flatMap(position => [1, 2].map(hideRank => ({
      label: "hiding cancels position " + position + " at page " + hideRank, position, hideRank,
    }))),
    { label: "hidden position study retains its already delivered Focus command",
      position: "learn", lostPosition: true, hideCommitted: true, accepted: true },
    ...[false, true].map(lateReveal => ({ label: "position Review reauthorizes after hiding " +
      (lateReveal ? "a pending reveal" : "a visible answer"), position: "review", conceal: true, lateReveal })),
    { label: "each position Review starts at move one while a lost launch retries its own session",
      position: "review", relaunch: true },
    { label: "leaving a pending position Review releases only the late session",
      position: "review", relaunch: true, lateStart: true },
    { label: "lost position start recovers without resolving another line", position:"learn", lostPosition:true },
    { label: "protected position never starts a session", position:"review", protectedPosition:true },
    { label: "empty position never starts a focus", position:"learn", emptyPosition:true },
    { label: "playback follows mounted recall and backlog Study", playback: true, names: ["First line", "Second line"] },
    { label: "accepted start with a lost reply and an unavailable Study status", accepted: true,
      failStatus: true, names: ["First line", "Second line"] },
    { label: "accepted start with renamed display labels", accepted: true, names: ["Former line title", "Renamed line"] },
    { label: "accepted start with an absent display label", accepted: true, names: ["First line", undefined] },
    { label: "an uncertain replay leaves the original command in the journal", accepted: true,
      uncertain: true, names: ["First line", "Second line"] },
    { label: "a withdrawn line that never accepted the original start", names: ["First line", "Second line"] },
    { label: "superseded Study day and revision", rollDay: true, names: ["Line A", "Line B"] },
    { label: "profile replacement and scoped Recall recovery", replace: true, names: ["Old profile line", "New profile line"] },
    { label: "navigation during recovery prevents a fresh start", leave: true, names: ["Line A", "Line B"] },
    { label: "an external publication refreshes availability at the same queue basis", availability: true,
      names: ["First line", "Second line"] },
    { label: "reload restores only the label for the current dataset and request", reload: true,
      names: ["First line", "Second line"] },
    { label: "issued Study ignores another dataset's focus when counts fail", foreignFocus: true },
    { label: "legacy ordinary addition waits for its dataset without blocking a focused addition",
      legacy: true, names: ["First line", "Second line"] },
    { label: "an accepted addition with a lost reply survives a wrong-profile POST",
      recoverAddition: "post", names: ["First line", "Second line"] },
    { label: "an admitted addition retains its journal when a receipt poll crosses profiles",
      recoverAddition: "poll", names: ["First line", "Second line"] },
    { label: "an admitted addition stops showing preparation when its worker exits",
      recoverAddition: "worker", names: ["First line", "Second line"] },
    { label: "a malformed and then missing receipt recovers the same addition identity",
      recoverAddition: "missing", names: ["First line", "Second line"] },
    { label: "a terminal unavailable addition is not silently submitted again",
      recoverAddition: "unavailable", names: ["First line", "Second line"] },
    { label: "a conflict from the owning dataset settles the addition",
      recoverAddition: "conflict", names: ["First line", "Second line"] },
    { label: "a profile switch during the start basis read cannot journal or start a new focus",
      switchDuringBasis: true, names: ["First line", "Second line"] },
  ]) {
    await t.test(scenario.label, async t => {
      const { window, document } = parseHTML("<html><body><div id='root'></div></body></html>");
      window.matchMedia = () => ({ matches: true });
      const session = new Map();
      const libraryKey = JSON.stringify(["tempo.drill.session","white","original","italian","second"]);
      const libraryId = "b".repeat(32);
      if (scenario.relaunch) session.set(libraryKey, libraryId);
      const legacyKey = "tempo.study.add-new";
      const savedLegacy = { request: "a".repeat(32), dataset: "replacement", day: firstDay, kind: "opening", quantity: 2 };
      if (scenario.legacy) session.set(legacyKey, JSON.stringify(savedLegacy));
      const storage = values => ({
        getItem: key => values.get(key) ?? null,
        setItem: (key, value) => values.set(key, value),
        removeItem: key => values.delete(key),
      });
      const globals = {
        window, document, HTMLElement: window.HTMLElement, IS_REACT_ACT_ENVIRONMENT: true,
        requestAnimationFrame: scenario.playback
          ? callback => setTimeout(() => callback(performance.now()), 1)
          : callback => setTimeout(callback, 0),
        cancelAnimationFrame: id => clearTimeout(id),
        getComputedStyle: () => ({ getPropertyValue: () => "" }),
        ResizeObserver: class { observe() {} disconnect() {} },
        sessionStorage: storage(session), localStorage: storage(new Map([["tempo-v2-board-sounds", "false"]])),
      };
      const previous = Object.fromEntries(Object.keys(globals).map(key => [key, Object.getOwnPropertyDescriptor(globalThis, key)]));
      for (const [key, value] of Object.entries(globals)) {
        Object.defineProperty(globalThis, key, { configurable: true, writable: true, value });
      }
      const restoreGeometry = scenario.playback || scenario.practice ? installBoardGeometry(window) : null;
      if (scenario.playback) {
        t.mock.timers.enable({ apis: ["setTimeout", "Date"], now: 1000 });
        t.mock.method(performance, "now", () => Date.now());
      }

      let dataset = "original";
      let day = firstDay;
      let revision = 0;
      let focus = null;
      let stalePolls = 0;
      let withdrawn = false;
      let oldDeliveries = 0;
      let recallDeliveries = 0;
      let failFocusStatus = false;
      let availability = scenario.availability ? false : true;
      let availabilityReads = 0;
      let countsDataset = scenario.foreignFocus ? null : dataset;
      let statusDataset = scenario.foreignFocus ? "replacement" : null;
      let contextDataset = null;
      let heldContext;
      let switchDuringBasis = false;
      let additionDataset = "original";
      let additionReceipt = null;
      let activeStudy = scenario.foreignFocus;
      const recovery = Promise.withResolvers();
      const resumes = [];
      let withheld = true;
      let replayHeld = false;
      const trace = [];
      const scopeReads = [];
      const availabilityDatasets = [];
      const scopeEffects = [];
      const additions = [];
      const additionDeliveries = [];
      const drills = [];
      const drillStops = [];
      const ranked = [];
      let rankingSignal;
      const playbackReads = [];
      let playbackDelay = 100;
      let playbackUnavailable = false;
      const stops = [];
      const deliveries = [];
      let settled;
      const nexts = [];
      const countsReads = [];
      const glyphReads = [];
      const unexpected = [];
      const chess = new Chess();
      const route = { fen: chess.fen(), moves: ["e2e4", "e7e5", "g1f3"] };
      const other = { ...repertoire, id: "other", example_line: "Other book" };
      const parkedKey = "tempo-opening-browser-draft:dataset:" + dataset;
      if (scenario.parked) {
        session.set("tempo-opening-browser-draft:last", dataset);
        session.set(parkedKey, JSON.stringify({
          ...route, name: "Other variation", color: "white", source: "library", destination: other,
          dataset, continuationId: "retained", start_at: 2,
          draftBranch: { dataset, color: "white", repertoire: other.id, line: "other-line" },
          saveRequest: { dataset, request: "retained-request", name: "Other variation", color: "white", route,
            destination: { kind: "existing", repertoire_id: other.id }, start_at: 2 },
        }));
      }
      const current = {
        dataset: "original", attempt: 91, kind: "tactic", activity_mode: "single_answer", color: "white",
        fen: chess.fen(), legal: chess.moves({ verbose: true }).map(move => move.lan),
        result: { rating: "Again", answers: ["e2e4"], display_move: "e2e4" },
      };
      const stale = () => Response.json({ code: "stale_dataset", error: "The Study dataset changed." }, { status: 409 });
      const accept = intent => {
        revision += 1;
        const { repertoire, color, line } = intent;
        focus = { request: intent.request, dataset, day, scope: { repertoire, color, line }, remaining_slots: 0, paused: false };
        scopeEffects.push({ line, dataset, day });
      };

      t.mock.method(globalThis, "fetch", async (path, options) => {
        const url = new URL(path, "http://tempo.test");
        switch (url.pathname) {
          case "/api/context": {
            const context = heldContext;
            heldContext = null;
            if (context) await context.promise;
            return Response.json({ dataset: contextDataset ?? dataset });
          }
          case "/api/settings/opening-playback":
            playbackReads.push(options.method ?? "GET");
            return playbackUnavailable
              ? Response.json({ error: "Pause unavailable" }, { status: 503 })
              : Response.json({ delay_ms: playbackDelay });
          case "/api/study": return Response.json(activeStudy ? current : null);
          case "/api/study/opening-corrections": return Response.json({ state: "unavailable" });
          case "/api/study/counts": {
            const fromDataset = scenario.foreignFocus ? countsDataset : dataset;
            countsReads.push(fromDataset);
            return fromDataset ? Response.json({ dataset: fromDataset, day, reviews: 0, new: 0, captured: 0, games: 0, immediate: 0, preparing: false })
              : Response.json({}, { status: 503 });
          }
          case "/api/study/card-notes":
          case "/api/study/tactic-title":
          case "/api/study/tactic-feedback/91":
            return Response.json(null);
          case "/api/study/notes/91/address": return Response.json(null);
          case "/api/move-glyphs/study/91": {
            glyphReads.push(url.search);
            assert.equal(activeStudy, true, "only the retained settled card requests glyphs");
            assert.equal(url.search, "?dataset=original&step=0");
            if (contextDataset === "replacement") return stale();
            return Response.json({ move: ["only_move"], played: [] });
          }
          case "/api/study/next": {
            const payload = JSON.parse(options.body);
            nexts.push(payload);
            if (scenario.destination && (stops.length || scopeEffects.length)) {
              if ((scenario.replacedFocus || scenario.peer) && payload.handoff) {
                focus = { ...focus, request: "other", scope: { ...focus.scope, line: "peer" } };
                return Response.json({ code: "focus_changed", error: "The selection changed." }, { status: 409 });
              }
              if ((scenario.outage || scenario.stalePoll) && nexts.filter(n => n.handoff).length === 1) {
                return Response.json({ code: "study_preparing" }, { status: 503 });
              }
            }
            activeStudy = false;
            return Response.json(null);
          }
          case "/api/openings/browse": {
            const {book, moves} = JSON.parse(options.body);
            const label = book ? scenario.name : "Italian";
            return Response.json({ kind: "page", disclosure_basis: "constant", books: scenario.position || scenario.fromBoard ? [{
              repertoire: {...repertoire, example_line:label}, revision: 34, next: scenario.fromBoard ? route.moves.slice(moves.length, moves.length + 1) : moves.length ? ["e7e5"] : ["e2e4"],
              in_book:true, matched:moves.length, lines:[],
            }] : [] });
          }
          case "/api/drill/position": {
            const input = JSON.parse(options.body);
            ranked.push(input);
            if (ranked.length === scenario.hideRank) {
              rankingSignal = options.signal;
              await recovery.promise; // Deliberately deliver despite cancellation.
            }
            if (scenario.lostPosition && input.previous?.line === "first") {
              return Response.json({kind:"page",best:{line:"second",exact:true,score:"07000"},after:null});
            }
            if (scenario.relaunch && input.previous?.line === "second") return Response.json({kind:"page",best:null,after:null});
            if (scenario.protectedPosition) return Response.json({kind:"withheld"});
            if (scenario.emptyPosition) return Response.json({kind:"page",best:null,after:null});
            return Response.json({kind:"page", best: input.after
              ? {line: scenario.lostPosition ? "first" : "second", exact:true, score:"08000"}
              : {line:"other",exact:true,score:"02000"}, after:input.after ? null : "page2"});
          }
          case "/api/openings/repertoires": return Response.json(scenario.fromBoard ? [repertoire, other] : [repertoire]);
          case "/api/openings/repertoires/other/white/lines":
            return Response.json({ kind: "page", disclosure_basis: "constant", rows: [
              { dataset, id: "other-line", repertoire_id: other.id, color: "white", route, start_at: 0, name: "Other line" },
            ] });
          case "/api/openings/repertoires/italian/white/lines":
            if (scenario.fromBoard) return Response.json({ kind: "page", disclosure_basis: "constant",
              rows: [["e7e5", "Italian line"], ["c7c5", "Other reply"]].map(([reply, name]) => ({
                dataset, id: reply, repertoire_id: repertoire.id, color: repertoire.color, name, start_at: 0,
                route: { fen: route.fen, moves: ["e2e4", reply, "g1f3", "b8c6", "f1c4"] },
              })) });
            return Response.json({ kind: "page", disclosure_basis: "constant",
              rows: (withdrawn ? ["second"] : ["first"]).map(id => ({
                dataset, id, repertoire_id: repertoire.id, color: repertoire.color, route, start_at: 0,
                name: scenario.names[id === "first" ? 0 : 1],
              })) });
          case scopePath: {
            if (options.method !== "POST") {
              if (switchDuringBasis) {
                switchDuringBasis = false;
                dataset = "replacement";
              }
              const addressDataset = url.searchParams.get("dataset");
              scopeReads.push({ addressDataset, dataset });
              if (addressDataset !== dataset) return stale();
              trace.push({ revision, day });
              if (scenario.peer && deliveries.length === 2) {
                focus = { dataset, day, request: "other", scope: { repertoire: "sicilian", color: "black", line: "peer" } };
              }
              if (scenario.stalePoll && (stops.length || scopeEffects.length)) {
                stalePolls++;
                return Response.json({ revision, day, focus: { dataset, day, request: "retained",
                  scope: { repertoire: "sicilian", color: "black", line: "najdorf" } } });
              }
              return failFocusStatus
                ? Response.json({ code: "view_unavailable" }, { status: 503 })
                : Response.json({ revision, day, focus: statusDataset ? {
                  dataset: statusDataset, request: "foreign", day, scope: { ...repertoire, line: null },
                  paused: false, remaining_slots: 0,
                } : focus });
            }
            const intent = JSON.parse(options.body);
            if (scenario.lostBoth || scenario.malformedStop) {
              deliveries.push(options.body);
              if (deliveries.length === 1) {
                if (intent.action === "start") {
                  trace.push(intent);
                  accept(intent);
                } else {
                  stops.push(intent);
                  focus = null;
                }
                settled = { request: intent.request, active: intent.action === "start" };
                if (scenario.malformedStop) return Response.json({});
              }
              if (scenario.lostBoth && deliveries.length < 3) throw new TypeError("Reply lost");
              return Response.json({ ...settled, active: settled.active && focus?.request === intent.request });
            }
            if (intent.action === "stop") {
              assert.equal(intent.dataset, dataset);
              assert.equal(intent.request, focus?.request);
              stops.push(intent);
              failFocusStatus = Boolean(scenario.outage);
              focus = scenario.replacedFocus ? { ...focus, request: "other" } : null;
              revision += 1;
              return Response.json({ request: intent.request, active: false });
            }
            trace.push(intent);
            assert.equal(session.get("tempo.opening-focus:" + intent.dataset), options.body, "send the journaled command");
            if (intent.dataset !== dataset) return stale();
            if (scenario.lostWiden) {
              if (focus.request === intent.request) return Response.json({ request: intent.request, active: true });
              accept(intent);
              throw new TypeError("Lost repertoire receipt");
            }
            if (intent.line === "first") {
              oldDeliveries += 1;
              if (oldDeliveries === 1) {
                if (scenario.accepted) accept(intent);
                if (scenario.hideCommitted) await recovery.promise;
                throw new TypeError("Start reply lost");
              }
              if (scenario.uncertain && oldDeliveries === 2) return Response.json({ active: true, request: "unrelated" });
              if (scenario.leave) {
                replayHeld = true;
                await recovery.promise;
              }
              if (focus?.request === intent.request) return Response.json({ request: intent.request, active: true });
            }
            if (intent.day !== day || intent.expected !== revision) {
              return Response.json({ request: intent.request, active: false });
            }
            if (intent.line === "first" && withdrawn) {
              return Response.json({ error: "This opening is no longer available" }, { status: 400 });
            }
            accept(intent);
            failFocusStatus = Boolean(scenario.failStatus || scenario.outage);
            return Response.json({ request: intent.request, active: true });
          }
          case scopePath + "/availability": {
            const addressDataset = url.searchParams.get("dataset");
            availabilityDatasets.push(addressDataset);
            availabilityReads += 1;
            if (addressDataset !== dataset || availability === null) return stale();
            return scenario.failStatus ? Response.json({ code: "view_unavailable" }, { status: 503 })
              : Response.json({ request: focus?.request, unseen: availability, waiting_for_retry: scenario.blocked && focus?.scope.line != null });
          }
          case "/api/study/add-new": {
            const intent = JSON.parse(options.body);
            assert.equal(intent.opening_focus, focus?.request);
            if (scenario.recoverAddition) {
              additionDeliveries.push({ method: "POST", body: options.body, servedBy: additionDataset });
              if (intent.dataset !== additionDataset) return stale();
              if (scenario.recoverAddition === "conflict") return Response.json({ status: "conflict" });
              if (scenario.recoverAddition === "unavailable") return Response.json({ status: "unavailable" });
              if (additionReceipt) {
                assert.equal(options.body, additionReceipt.body);
                return Response.json(additionReceipt.reply);
              }
              additions.push(intent);
              additionReceipt = { body: options.body, reply: { status: "added", added: 1 } };
              if (["post", "poll"].includes(scenario.recoverAddition)) additionDataset = "replacement";
              if (scenario.recoverAddition === "post") throw new TypeError("Addition committed, reply lost");
              return Response.json({ status: "pending" });
            }
            additions.push(intent);
            if (focus) focus = { ...focus, remaining_slots: 1 };
            return Response.json({ status: "added", added: 1 });
          }
          case "/api/drill/reveal":
          case "/api/drill/resume": {
            const intent = JSON.parse(options.body);
            if (url.pathname.endsWith("resume")) {
              resumes.push(intent);
              if (withheld) return Response.json({ code: "opening_answer_withheld",
                error: "Finish the blind exercise." }, { status: 409 });
            } else if (scenario.lateReveal) await recovery.promise;
            return Response.json({session_id: intent.session_id, incarnation:"issued", revision:1,
              status:"playing", color:"white", fen:route.fen, legal_moves:["e2e4"], revealed_uci:"e2e4"});
          }
          case "/api/drill/start": {
            const intent = JSON.parse(options.body);
            drills.push(intent);
            if (intent.dataset !== dataset) return stale();
            recallDeliveries += 1;
            if (scenario.conceal) return Response.json({session_id:intent.session_id, incarnation:"issued",
              revision:0, status:"playing", color:"white", fen:route.fen, legal_moves:["e2e4"]});
            if (scenario.relaunch) {
              if (recallDeliveries === 1) throw new TypeError("Lost Review start");
              if (scenario.lateStart && recallDeliveries === 2) await recovery.promise;
              const resumed = intent.session_id === libraryId ||
                (recallDeliveries > 2 && intent.session_id === drills[0].session_id);
              const board = new Chess();
              if (resumed) { board.move("e4"); board.move("e5"); }
              return Response.json({ session_id:intent.session_id, incarnation:"issued", color:"white",
                revision:resumed ? 1 : 0, status:"playing", fen:board.fen(), legal_moves:[resumed ? "g1f3" : "e2e4"] });
            }
            if (scenario.playback) {
              return Response.json({ session_id: intent.session_id, incarnation: "issued", color: "white",
                revision: 0, status: "playing", fen: route.fen, revealed_uci: "e2e4", legal_moves: ["e2e4"] });
            }
            return Response.json({ session_id: intent.session_id, incarnation: "issued", color: "white",
              revision: 0, status: "empty", fen: "", legal_moves: [] });
          }
          case "/api/drill/move": {
            const intent = JSON.parse(options.body);
            assert.deepEqual(intent, { session_id: drills[0].session_id, incarnation: "issued", revision: 0, uci: "e2e4" });
            const position = new Chess(route.fen);
            position.move("e4");
            position.move("e5");
            return Response.json({ session_id: intent.session_id, incarnation: "issued", color: "white",
              revision: 1, status: "playing", fen: position.fen(), last_move: "e7e5", legal_moves: ["g1f3"],
              playback: { before: route.fen, moves: ["e2e4", "e7e5"], reset: false } });
          }
          case "/api/games/tactical-trends":
            return Response.json({ code: "view_unavailable" }, { status: 503 });
          case "/api/tactics/packs": return Response.json({ dataset, revision: null, themes: [] });
          case "/api/drill/restart":
            return Response.json({ code: "drill_session_expired", error: "Session expired." }, { status: 409 });
          case "/api/drill/stop":
            drillStops.push(JSON.parse(options.body));
            return Response.json({stopped:true});
          default:
            if (url.pathname.startsWith("/api/study/add-new/") && ["poll", "worker", "missing"].includes(scenario.recoverAddition)) {
              const addressDataset = url.searchParams.get("dataset");
              additionDeliveries.push({ method: "GET", path, servedBy: additionDataset });
              const request = JSON.parse(additionReceipt.body).request;
              assert.equal(url.pathname, "/api/study/add-new/" + request);
              if (scenario.recoverAddition === "worker" && additionDeliveries.length === 2) {
                return Response.json({ code: "study_preparation_unavailable" }, { status: 503 });
              }
              if (scenario.recoverAddition === "missing") {
                if (additionDeliveries.length === 2) return new Response("{", { status: 200 });
                return Response.json({ status: "missing" });
              }
              if (addressDataset && addressDataset !== additionDataset) return stale();
              // Both profiles may have the same request ID. The unscoped URL would read B's row.
              return Response.json(additionReceipt.reply);
            }
            unexpected.push(path);
            return Response.json({ error: "Unexpected request" }, { status: 404 });
        }
      });

      const button = name => [...document.querySelectorAll("button")].find(element =>
        element.textContent.trim() === name || element.getAttribute("aria-label") === name);
      const click = name => act(async () => {
        const target = button(name);
        assert.ok(target && !target.disabled, name);
        target.click();
      });
      const until = async (predicate, label) => {
        for (let tick = 0; tick < 70 && !predicate(); tick += 1) {
          await act(() => scenario.playback ? t.mock.timers.tick(10) : new Promise(resolve => setTimeout(resolve, 10)));
        }
        assert.ok(predicate(), label);
      };
      async function chooseLine(name) {
        await click("Openings");
        const active = () => document.querySelector("#main-navigation [aria-current=page]")?.textContent;
        assert.equal(active(), "Openings");
        assert.equal(document.querySelectorAll(".app-header button[aria-haspopup=dialog]").length, 1);
        await click("Repertoires");
        assert.equal(document.querySelector('nav[aria-label="Openings"] [aria-pressed=true]').textContent, "Repertoires");
        const browse = "View saved lines in Italian (white)";
        await until(() => button(browse), "repertoire choices are available");
        await click(browse);
        const study = "Study line " + name;
        await until(() => button(study), "selected saved line is available");
        if (withdrawn) assert.equal(Boolean(button("Study line " + scenario.names[0])), false, "the old line was withdrawn");
        await click(study);
        assert.equal(active(), "Openings", "choosing a line stays within Openings");
      }
      const module = { exports: {} };
      new Function("require", "module", "exports", bundle.text)(createRequire(import.meta.url), module, module.exports);
      const { App, Notifications } = module.exports;
      const root = createRoot(document.querySelector("#root"));
      const mount = key => act(async () => root.render(createElement(Notifications, null, createElement(App, { key }))));
      const focusHeading = () => document.querySelector('[aria-label="Focused opening study"] h2')?.textContent;
      const addSlot = "Add 1 opening slot for today";
      try {
        await mount("app");
        if (scenario.retained) {
          focus = { dataset, day, request: "retained", remaining_slots: 2, paused: false,
            scope: { repertoire: "sicilian", color: "black", line: "najdorf" } };
          if (scenario.destination) {
            availability = scenario.blocked;
            if (scenario.title) session.set("tempo.opening-focus-label", JSON.stringify({
              request: "retained", dataset, name: scenario.title,
            }));
            await mount("reload");
            await until(() => availabilityReads > 0, "read retained line");
            if (scenario.title) assert.ok(focusHeading().includes(scenario.title));
            const destination = "Continue with " + scenario.destination;
            assert.ok(button(destination), destination);
            assert.match(document.body.textContent, scenario.blocked ? /other cards/ : /learned the available moves/);
            assert.equal(stops.length + scopeEffects.length, 0);
            const before = nexts.length;
            await click(destination);
            if (scenario.lostBoth) {
              await until(() => button("Retry continuation"), "uncertain change still recoverable");
              assert.equal(nexts.length, before);
              assert.equal(deliveries.length, 2);
              if (scenario.peer) await until(() => focus?.request === "other", "peer observed");
              if (scenario.newerStart) {
                const newer = JSON.stringify({ ...JSON.parse(deliveries[0]), request: "newer" });
                session.set(journalKey, newer);
                await click("Retry continuation");
                assert.equal(session.get(journalKey), newer);
                assert.equal(deliveries.length, 2);
                assert.equal(nexts.length, before);
                return;
              }
              await click("Retry continuation");
              assert.deepEqual(deliveries, Array(3).fill(deliveries[0]));
              assert.equal(button("Retry continuation"), undefined);
              if (scenario.peer && scenario.destination !== "Daily Study") {
                assert.equal(nexts.length, before);
                assert.match(document.body.textContent, /selection changed/);
                return;
              }
            }
            if (scenario.malformedStop) assert.deepEqual(deliveries, Array(2).fill(deliveries[0]));
            const total = before + (scenario.outage || scenario.stalePoll ? 2 : 1);
            await until(() => nexts.length >= total, "loads the next card");
            if (scenario.stalePoll) assert.ok(stalePolls > 0);
            const daily = scenario.destination === "Daily Study";
            const handoff = { destination: daily ? "daily" : "repertoire", day,
              request: daily ? "retained" : trace.find(value => value.action === "start").request };
            assert.deepEqual(nexts.slice(before), Array(total - before).fill({ dataset, after: null, handoff }));
            if (scenario.replacedFocus || scenario.peer) {
              await until(() => document.body.textContent.includes("The selection changed."), "terminal selection conflict");
              assert.equal(focus.request, "other");
              assert.equal(button("Retry next card"), undefined);
              await until(() => button(destination), "refreshed selection permits a new choice");
              return;
            }
            if (scenario.destination === "Daily Study") {
              assert.deepEqual(stops, [{ action: "stop", request: "retained", dataset }]);
              assert.equal(focus, null);
            } else {
              assert.deepEqual(focus.scope, { repertoire: "sicilian", color: "black", line: null });
              assert.equal(stops.length, 0);
              assert.equal(scopeEffects.length, 1);
              assert.equal(session.has(journalKey), false);
            }
            assert.deepEqual([additions, unexpected], [[], []]);
            return;
          }
          availability = false;
          session.set(JSON.stringify(["tempo.drill.session", "white", null, null, null]), libraryId);
          await mount("reload");
          await until(() => button("Drill learned moves"), "finished focus offers recall");
          await click("Drill learned moves");
          await until(() => drills.length || resumes.length, "Drill addresses the finished selection");
          assert.deepEqual(resumes, []);
          assert.equal(drills[0].color, "black");
          assert.equal(drills[0].dataset, dataset);
          assert.deepEqual(drills[0].repertoire_ids, ["sicilian"]);
          assert.equal(drills[0].line, "najdorf");
          assert.notEqual(drills[0].session_id, libraryId);
          return;
        }
        if (scenario.foreignFocus) {
          await until(() => button("Next card"), "A's issued result is usable");
          await until(() => document.querySelector('[alt="Only move"]'), "A's settled result can show its optional glyph");
          assert.deepEqual(glyphReads, ["?dataset=original&step=0"]);
          assert.equal(Boolean(button("End focused study")), false, "B cannot stop focus from A's issued Study");
          assert.equal(Boolean(button(addSlot)), false, "B cannot add slots from A's issued Study");
          const retryStatus = "Retry focused study status";
          await until(() => button(retryStatus), "the foreign status can be retried");
          assert.equal(availabilityReads, 0);
          assert.deepEqual(trace.filter(item => item.action), []);
          assert.deepEqual(stops, []);
          assert.deepEqual(additions, []);

          contextDataset = "replacement";
          statusDataset = null;
          focus = { dataset, request: "current", day, scope: { repertoire: "italian", color: "white", line: "second" },
            paused: false, remaining_slots: 0 };
          const statusesBefore = trace.length;
          await click(retryStatus);
          assert.equal(trace.length, statusesBefore + 1, "an active focus is checked against the current context");
          assert.equal(Boolean(button("End focused study")), false);
          assert.equal(Boolean(button(addSlot)), false);

          contextDataset = "original";
          countsDataset = "replacement";
          await act(async () => window.dispatchEvent(new window.Event("focus")));
          assert.ok(countsReads.includes("replacement"), "the server delivered counts for another dataset");
          await click(retryStatus);
          await until(() => button("End focused study"), "a matching focus appears with stale counts");
          assert.equal(focusHeading(), "Learning new moves from a saved line");
          assert.ok(button(addSlot));
          await click("Next card");
          assert.deepEqual(nexts, [{ dataset: "original", after: 91 }]);
          assert.deepEqual(unexpected, []);
          return;
        }
        if (scenario.fromBoard) {
          await click("Openings");
          if (scenario.parked) {
            await until(() => button("Resume line draft"), "the retained branch can be resumed");
            await click("Resume line draft");
            await until(() => button("Retry save"), "the other branch is mounted");
            await click("Browse");
          }
          const parked = session.get(parkedKey);
          const initialNext = nexts.slice();
          for (const move of ["Italian (white)", "e4", "e5", "Choose a guided walkthrough"]) {
            await until(() => button(move), move);
            await click(move);
          }
          await until(() => button("Guided walkthrough from here"), "use Browse selection instead of the previous branch");
          const matching = [...document.querySelectorAll("button")].filter(el => el.textContent === "Guided walkthrough from here");
          assert.equal(matching.length, 1, "the other reply is not a continuation of e4 e5");
          assert.ok(button("Study line Other reply"));
          await click("Guided walkthrough from here");
          await click("Start walkthrough");
          assert.match(document.body.textContent, /After 1…e5 · Play 2.Nf3/);
          assert.match(document.body.textContent, /Ungraded walkthrough/);
          assert.equal(button("Show move"), undefined);
          const play = move => act(async () => playBoardMove(window, document.querySelector('[aria-label="Interactive chessboard"]'), move));
          await play("g1f3");
          await until(() => document.body.textContent.includes("After 2…Nc6"), "opponent replies automatically");
          assert.match(document.body.textContent, /After 2…Nc6 · Play 3.Bc4/);
          assert.equal(button("Show move"), undefined);
          await play("f1c4");
          await until(() => document.body.textContent.includes("Completed 2.Nf3 through 3.Bc4"), "play only the continuation");
          assert.equal(session.get(parkedKey), parked);
          assert.deepEqual([scopeEffects, additions, drills, ranked, nexts, unexpected], [[], [], [], [], initialNext, []]);
          return;
        }
        if (scenario.position) {
          await click("Openings");
          await until(() => button("Italian (white)"), "choose a repertoire");
          await click("Italian (white)");
          await until(() => button("e4"), "next move");
          await click("e4");
          await until(() => button("e5"), "next position");
          await click("Study this line");
          assert.deepEqual(ranked, [], "the mode must be chosen first");
          await click(scenario.position === "review" ? "Review" : "Learn new moves");
          const expected = { dataset:"original",repertoire:"italian",color:"white",mode:scenario.position,
            revision:34,moves:["e2e4"],previous:null };
          if (scenario.conceal) {
            const visibleAnswer = () => document.body.textContent.includes("Correct the move");
            const visibility = hidden => act(async () => {
              Object.defineProperty(document, "hidden", {value:hidden, configurable:true});
              document.dispatchEvent(new window.Event("visibilitychange"));
            });
            await click("Show move");
            if (!scenario.lateReveal) assert.ok(visibleAnswer());
            await visibility(true);
            assert.equal(visibleAnswer(), false);
            assert.ok(!document.querySelector('[aria-label="Interactive chessboard"]'));
            await visibility(false);
            await act(async () => recovery.resolve());
            const address = {session_id:drills[0].session_id, incarnation:"issued"};
            assert.deepEqual(resumes, [address]);
            assert.equal(visibleAnswer(), false);
            assert.ok(!document.querySelector('[aria-label="Interactive chessboard"]'));
            withheld = false;
            await click("Retry");
            assert.deepEqual(resumes, [address, address]);
            assert.ok(visibleAnswer());
            assert.equal(drills.length, 1);
          } else if (scenario.relaunch) {
            await click("Retry");
            assert.deepEqual(drills[0], drills[1], "a lost launch keeps its original identity");
            assert.deepEqual(drillStops, []);
            await click("Openings");
            if (scenario.lateStart) {
              assert.deepEqual(drillStops, []);
              await act(async () => recovery.resolve());
            }
            await until(() => button("e5"), "restored position");
            await click("Study this line");
            await click("Review");
            assert.equal(drills.length, 3);
            assert.notEqual(drills[2].session_id, drills[0].session_id, "fresh Review cannot resume the abandoned session");
            assert.notEqual(drills[0].session_id, libraryId, "position Review cannot resume Library");
            assert.deepEqual(drillStops, [{session_id:drills[0].session_id, incarnation:"issued", revision:0}]);
            assert.equal(session.get(libraryKey), libraryId);
            assert.equal(drills[2].line, "second");
            const fen = () => document.querySelector('[aria-label="Interactive chessboard"]')?.getAttribute("data-fen");
            await until(() => fen() === route.fen, "fresh Review begins at move one");
            if (!scenario.lateStart) {
              await click("Openings");
              await until(() => button("e5"), "revisit first scope");
              await click("e5");
              await until(() => button("Study this line"), "second scope");
              await click("Study this line");
              await click("Review");
              assert.deepEqual(ranked.at(-1).previous, null);
              await click("Openings");
              await until(() => button("1. e4"), "seek earlier position");
              await click("1. e4");
              await until(() => button("e5"), "return to first scope");
              await click("Study this line");
              const before = ranked.length;
              await click("Review");
              assert.deepEqual(ranked[before].previous, { line:"second", exact:true, score:"08000" });
            }
            assert.deepEqual(scopeEffects, []);
          } else if (scenario.hideRank || scenario.hideCommitted) {
            const pending = session.get(journalKey);
            const pages = [expected, {...expected, after: "page2"}].slice(0, scenario.hideRank ?? 2);
            assert.deepEqual(ranked, pages);
            assert.equal(Boolean(pending), Boolean(scenario.hideCommitted));
            Object.defineProperty(document, "hidden", {value:true, configurable:true});
            const visibility = () => act(async () => document.dispatchEvent(new window.Event("visibilitychange")));
            await visibility();
            await act(async () => recovery.resolve());
            assert.deepEqual(ranked, pages, "a hidden page never requests another page");
            assert.deepEqual(drills, [], "a hidden ranking never starts Recall");
            assert.deepEqual(trace.filter(item => item.action), pending ? [JSON.parse(pending)] : [],
              "no new Focus starts after hiding");
            assert.equal(session.get(journalKey), pending, "an uncertain command stays recoverable");
            if (scenario.hideRank) assert.equal(rankingSignal.aborted, true);
            delete document.hidden;
            await visibility();
            assert.ok(button("Learn new moves") && button("Review"), "showing restores the chooser");
            assert.deepEqual(ranked, pages);
            if (pending) {
              await click("Learn new moves");
              await until(() => button("End focused study"), "resume accepted intent");
              assert.deepEqual(trace.filter(item => item.action), [JSON.parse(pending), JSON.parse(pending)]);
              assert.deepEqual(ranked, pages, "replay never ranks a new line");
              assert.deepEqual(scopeEffects, [{line:"first", dataset, day}]);
            } else {
              assert.deepEqual(scopeEffects, []);
            }
          } else if (scenario.protectedPosition || scenario.emptyPosition) {
            assert.deepEqual(ranked,[expected]);
            assert.match(document.querySelector("[role=alert]").textContent,
              scenario.protectedPosition ? /Finish the active/ : /No new moves/);
            assert.deepEqual(scopeEffects,[]);
            assert.deepEqual(drills,[]);
          } else {
            assert.deepEqual(ranked,[expected,{...expected,after:"page2"}]);
            if (scenario.position === "review") {
              assert.deepEqual(drills,[{session_id:drills[0].session_id,color:"white",
                repertoire_ids:["italian"],line:"second",dataset:"original"}]);
              assert.deepEqual(scopeEffects,[]);
            } else {
              if (scenario.lostPosition) {
                const pending = JSON.parse(session.get(journalKey));
                await click("Learn new moves");
                assert.deepEqual(trace.filter(item=>item.action), [pending,pending]);
                assert.equal(ranked.length,2,"replay does not rank again");
              }
              await until(() => button("End focused study"),"focused study");
              assert.deepEqual(scopeEffects,[{line:scenario.lostPosition ? "first" : "second",dataset,day}]);
              if (scenario.lostPosition) {
                await click("Openings");
                await until(() => button("e5"), "return to the same position after recovery");
                await click("Study this line");
                await click("Learn new moves");
                assert.deepEqual(ranked[2].previous, {line:"first",exact:true,score:"08000"});
                assert.deepEqual(scopeEffects.map(effect => effect.line), ["first", "second"]);
              }
              assert.deepEqual(drills,[]);
            }
          }
          assert.deepEqual(additions,[]);
          assert.deepEqual(unexpected,[]);
          return;
        }
        await chooseLine(scenario.names[0]);
        if (scenario.practice) {
          const initialNext = nexts.slice();
          await click("Guided walkthrough from a chosen move");
          const select = [...document.querySelectorAll("select")].find(el => el.textContent.includes("2.Nf3"));
          await act(async () => {
            select.querySelector('option[value="2"]').selected = true;
            select.dispatchEvent(new window.Event("change", { bubbles: true }));
          });
          await click("Start walkthrough");
          assert.match(document.body.textContent, /After 1…e5 · Play 2.Nf3/);
          assert.match(document.body.textContent, /Ungraded walkthrough/);
          assert.equal(button("Show move"), undefined);
          const play = move => act(async () => playBoardMove(window, document.querySelector('[aria-label="Interactive chessboard"]'), move));
          await play("d2d4");
          assert.match(document.body.textContent, /After 1…e5 · Play 2.Nf3/);
          assert.doesNotMatch(document.body.textContent, /Try again|Show move/);
          await play("g1f3");
          await until(() => document.body.textContent.includes("Completed 2.Nf3"), "accepted the selected move");
          Object.defineProperty(document, "hidden", { configurable: true, value: true });
          await act(async () => document.dispatchEvent(new window.Event("visibilitychange")));
          delete document.hidden;
          await act(async () => document.dispatchEvent(new window.Event("visibilitychange")));
          assert.equal(Boolean(button("Repeat walkthrough")), false);
          assert.equal(Boolean(button("Guided walkthrough from a chosen move")), false);
          assert.deepEqual([scopeEffects, additions, drills, ranked, nexts, unexpected], [[], [], [], [], initialNext, []]);
          return;
        }
        if (scenario.playback) {
          const foreground = () => act(async () => window.dispatchEvent(new window.Event("focus")));
          await foreground();
          assert.deepEqual(playbackReads, ["GET"], "the opening selector does not read the pause");

          const tick = ms => act(async () => t.mock.timers.tick(ms));
          playbackUnavailable = true;
          assert.match(document.body.textContent, /Drill misses and reveals go to Study as Again/);
          assert.doesNotMatch(document.body.textContent, /without changing review dates/);
          await click("Recall learned moves");
          assert.equal(recallDeliveries, 1, "an unavailable optional value does not block Drill start");
          assert.deepEqual(playbackReads, ["GET", "GET"], "entering scoped Drill looks up the pause");
          playbackUnavailable = false;
          playbackDelay = 750;
          await foreground();
          assert.deepEqual(playbackReads, ["GET", "GET", "GET"], "focused Drill refreshes the pause");
          playbackUnavailable = true;
          await foreground();
          assert.equal(playbackReads.length, 4);

          const fen = () => document.querySelector('[aria-label="Interactive chessboard"]').getAttribute("data-fen");
          assert.equal(button("Play shown move"), undefined);
          await tick(700);
          await act(async () => playBoardMove(window, document.querySelector('[aria-label="Interactive chessboard"]'), "e2e4"));
          await tick(5);
          const preview = fen();
          assert.notEqual(preview, route.fen);
          await tick(180);
          await tick(1);
          await tick(100);
          assert.equal(fen(), preview, "the old 100 ms pause cannot release the automatic reply");
          await tick(649);
          assert.equal(fen(), preview);
          await tick(1);
          assert.notEqual(fen(), preview, "the saved 750 ms pause controls the automatic reply");
          await tick(180);
          await tick(1);

          playbackUnavailable = false;
          await click("Openings");
          await foreground();
          assert.equal(playbackReads.length, 4, "leaving Drill stops its focus reads");
          await click("Tactics");
          assert.equal(playbackReads.length, 4, "the tactical dashboard leaves pause lookup inactive");
          await click("Captured");
          assert.equal(playbackReads.length, 5, "the mounted backlog Study reads on entry");
          await foreground();
          assert.equal(playbackReads.length, 6, "the mounted backlog Study refreshes on focus");
          await click("Packs");
          await foreground();
          assert.equal(playbackReads.length, 6, "leaving backlog Study stops its focus reads");
          assert.deepEqual(scopeEffects, []);
          assert.deepEqual(unexpected, []);
          return;
        }
        trace.length = 0;
        if (scenario.switchDuringBasis) {
          switchDuringBasis = true;
          await click("Learn new moves");
          assert.deepEqual(scopeReads.at(-1), { addressDataset: "original", dataset: "replacement" });
          assert.match(document.querySelector("[role=alert]").textContent, /dataset changed/);
          assert.equal(session.has(journalKey), false, "the foreign revision did not create a local command");
          assert.deepEqual(trace, [], "the stale basis did not deliver a start");
          assert.deepEqual(scopeEffects, []);
          return;
        }
        await click("Learn new moves");
        assert.match(document.querySelector("[role=alert]").textContent, /Start reply lost/);
        const original = JSON.parse(session.get(journalKey));
        assert.deepEqual(trace, [{ revision: 0, day: firstDay }, original]);
        assert.deepEqual(original, { action: "start", request: original.request, dataset: "original",
          repertoire: "italian", color: "white", line: "first", expected: 0, day: firstDay });
        withdrawn = true;
        if (scenario.rollDay) {
          day = laterDay;
          revision = 14;
        }
        await chooseLine(scenario.names[1]);
        trace.length = 0;
        if (scenario.replace) dataset = "replacement";
        await click("Learn new moves");

        if (scenario.replace) {
          assert.deepEqual(trace, [original]);
          assert.match(document.querySelector("[role=alert]").textContent, /dataset changed/);
          assert.deepEqual(JSON.parse(session.get(journalKey)), original);
          await click("Recall learned moves");
          assert.match(document.querySelector("[role=alert]").textContent, /dataset changed/);
          assert.equal(recallDeliveries, 0);
          assert.deepEqual(drills, [], "context rejected the previous selection before sending Start");

          await chooseLine(scenario.names[1]);
          await click("Recall learned moves");
          assert.equal(recallDeliveries, 1);
          assert.deepEqual(drills[0], { session_id: drills[0].session_id, color: "white",
            repertoire_ids: ["italian"], line: "second", dataset: "replacement" });
          await click("Try again");
          assert.match(document.querySelector("[role=alert]").textContent, /Session expired/);
          dataset = "original";
          await click("Retry");
          assert.match(document.querySelector("[role=alert]").textContent, /dataset changed/);
          assert.equal(recallDeliveries, 1);
          assert.notEqual(drills[1].session_id, drills[0].session_id);
          assert.deepEqual(drills[1], { ...drills[0], session_id: drills[1].session_id });

          dataset = "replacement";
          await chooseLine(scenario.names[1]);
          trace.length = 0;
        } else if (scenario.leave) {
          await until(() => replayHeld, "the original delivery is in flight");
          await click("Openings");
          await act(async () => recovery.resolve());
          assert.deepEqual(trace, [original]);
          assert.equal(session.has(journalKey), false);
          assert.equal(button("Openings").getAttribute("aria-current"), "page");
          assert.deepEqual(scopeEffects, []);
          assert.deepEqual(unexpected, []);
          return;
        } else if (scenario.uncertain) {
          assert.deepEqual(trace, [original], "no new revision read or replacement start while the original delivery is uncertain");
          assert.deepEqual(JSON.parse(session.get(journalKey)), original);
          assert.match(document.querySelector("[role=alert]").textContent, /Could not confirm/);
          trace.length = 0;
        }

        if (scenario.replace || scenario.uncertain) await click("Learn new moves");
        if (scenario.failStatus) {
          await until(() => button("Retry focused study status"), "Study status failure has a bounded recovery action");
          assert.equal(Boolean(button("End focused study")), false);
          const commandsBeforeRetry = trace.filter(item => item.action);
          failFocusStatus = false;
          await click("Retry focused study status");
          assert.deepEqual(trace.filter(item => item.action), commandsBeforeRetry, "status Retry does not repeat the accepted start");
        }
        await until(() => button("End focused study"), "settled selection enters Study");
        const expected = scenario.rollDay ? 14 : Number(Boolean(scenario.accepted));
        const offset = Number(!scenario.replace);
        assert.deepEqual(trace.slice(0, offset), scenario.replace ? [] : [original]);
        assert.deepEqual(trace[offset], { revision: expected, day });
        const started = trace[offset + 1];
        assert.deepEqual(started, { action: "start", request: started.request, dataset,
          repertoire: "italian", color: "white", line: "second", expected, day });
        assert.notEqual(started.request, original.request);
        assert.deepEqual(scopeEffects, [
          ...(scenario.accepted ? [{ line: "first", dataset, day: firstDay }] : []),
          { line: "second", dataset, day },
        ]);
        assert.equal(session.has(journalKey), Boolean(scenario.replace));
        assert.deepEqual(additions, [], "starting a focus never adds a slot");
        if (scenario.availability) {
          const fullyLearned = () => document.querySelector("main").textContent.includes("You’ve learned the available moves");
          await until(fullyLearned, "the server can report that no unseen moves remain");
          assert.equal(Boolean(button(addSlot)), false);
          const readsBefore = availabilityReads;
          availability = null;
          await click("Check again");
          await until(() => button(addSlot), "failed revalidation restores the optional Add control");
          assert.ok(availabilityReads > readsBefore);
          assert.equal(availabilityDatasets.at(-1), dataset, "availability sends the focused dataset");
          const readsBeforePublication = availabilityReads;
          availability = true;
          await click("Check again");
          await until(() => availabilityReads > readsBeforePublication, "Check again refreshes the unchanged focus");
          assert.equal(fullyLearned(), false);
          assert.equal(focus.request, started.request);
          assert.ok(nexts.every(intent => intent.dataset === dataset && intent.after === null));
        }
        if (scenario.reload) {
          assert.equal(focusHeading(), "Learning new moves from Second line");
          await mount("reload");
          await until(() => button("End focused study"), "reloaded Study finds the accepted focus");
          assert.equal(focusHeading(), "Learning new moves from Second line");
          focus = { ...focus, request: "another-focus", scope: { ...focus.scope, line: null } };
          await mount("external-focus");
          await until(() => button("End focused study"), "reloaded Study finds another selection");
          assert.equal(focusHeading(), "Learning new moves from a repertoire");
          assert.deepEqual(additions, []);
          assert.deepEqual(unexpected, []);
          return;
        }
        if (scenario.recoverAddition) {
          const journal = "tempo.study.add-new:original";
          const retry = "Retry addition";
          const recoveryMessage = "Return to the original Study profile to confirm this addition.";
          const visibilityChange = () => act(async () => document.dispatchEvent(new window.Event("visibilitychange")));
          await click(addSlot);
          if (scenario.recoverAddition === "unavailable") {
            assert.match(document.querySelector("main").textContent, /could not prepare those cards/);
            assert.equal(session.has(journal), false);
            await act(async () => new Promise(resolve => setTimeout(resolve, 350)));
            assert.equal(additionDeliveries.length, 1, "terminal receipt never creates a new request");
            return;
          }
          if (scenario.recoverAddition === "conflict") {
            assert.match(document.querySelector("main").textContent, /request no longer matches/);
            assert.equal(session.has(journal), false);
            assert.equal(additions.length, 0);
            return;
          }
          const saved = session.get(journal);
          const intent = JSON.parse(saved);
          assert.equal(intent.opening_focus, started.request);
          assert.equal(intent.dataset, "original");
          if (scenario.recoverAddition === "missing") {
            await visibilityChange();
            await until(() => additionDeliveries.length === 3, "malformed status is automatically polled again");
            assert.equal(session.get(journal), saved);
            await visibilityChange();
            await until(() => !session.has(journal), "missing status is reconciled by exact original POST");
            assert.deepEqual(additionDeliveries.map(delivery => delivery.method), ["POST", "GET", "GET", "POST"]);
            assert.deepEqual(additionDeliveries.at(-1), additionDeliveries[0]);
            assert.deepEqual(additions, [intent]);
            return;
          }
          if (scenario.recoverAddition === "worker") {
            await visibilityChange();
            await until(() => document.querySelector("main").textContent.includes("Reconnecting to confirm your addition"), "worker loss reconnects");
            assert.equal(button(retry), undefined);
            assert.equal(session.get(journal), saved);
            await until(() => !session.has(journal), "automatic receipt poll settles the original addition");
            assert.deepEqual(additionDeliveries.at(-1), { method: "GET",
              path: "/api/study/add-new/" + intent.request + "?dataset=original", servedBy: "original" });
            assert.deepEqual(additions, [intent]);
            assert.deepEqual(unexpected, []);
            return;
          }
          if (scenario.recoverAddition === "post") {
            await until(() => additionDeliveries.length === 2, "the lost acceptance is automatically retried");
            assert.equal(contextDataset, null, "the last observed context still identifies A");
            assert.deepEqual(additionDeliveries[1], { method: "POST", body: saved, servedBy: "replacement" });
          } else {
            await visibilityChange();
            assert.deepEqual(additionDeliveries[1], { method: "GET",
              path: "/api/study/add-new/" + intent.request + "?dataset=original", servedBy: "replacement" });
          }
          await until(() => document.querySelector("main").textContent.includes(recoveryMessage), "the profile change is shown");
          assert.equal(session.get(journal), saved, "the other profile cannot settle the original addition");
          assert.deepEqual(additions, [intent], "the addition committed once in A");

          contextDataset = "replacement";
          const deliveredBefore = additionDeliveries.length;
          await visibilityChange();
          await click(retry);
          assert.equal(additionDeliveries.length, deliveredBefore, "retry and visibility cannot send A's envelope into known B");
          assert.equal(session.get(journal), saved);
          if (scenario.recoverAddition === "poll") {
            activeStudy = true;
            await mount("reloaded-pending-addition");
            await until(() => button(retry), "reload leaves recovery available for A's retained Study card");
            assert.deepEqual(glyphReads, ["?dataset=original&step=0"]);
            assert.equal(document.querySelector('[alt="Only move"]'), null, "a foreign profile supplies no glyph");
            assert.equal(additionDeliveries.length, deliveredBefore, "reload checks context before recovering from A's journal");
            assert.equal(session.get(journal), saved);
          }

          contextDataset = "original";
          additionDataset = "original";
          const context = heldContext = Promise.withResolvers();
          await click(retry);
          await until(() => !heldContext, "recovery reads the original profile before delivery");
          Object.defineProperty(document, "hidden", { value: true, configurable: true });
          await visibilityChange();
          await act(async () => context.resolve());
          assert.equal(additionDeliveries.length, deliveredBefore, "a context reply cannot start a hidden delivery");
          assert.equal(session.get(journal), saved);
          delete document.hidden;
          await visibilityChange();
          await until(() => !session.has(journal), "A recovers and confirms the original receipt");
          assert.deepEqual(additionDeliveries.at(-1), { method: "POST", body: saved, servedBy: "original" });
          assert.deepEqual(additions, [intent], "replaying the accepted addition did not add another slot");
          assert.deepEqual(unexpected, []);
          return;
        }
        if (!scenario.replace) {
          await click(addSlot);
          assert.equal(additions.length, 1);
          assert.deepEqual(additions[0], { request: additions[0].request, dataset, day,
            kind: "opening", quantity: 1, opening_focus: started.request });
        }
        if (scenario.legacy) {
          assert.equal(session.get(legacyKey), JSON.stringify(savedLegacy));
          dataset = "replacement";
          focus = null;
          await mount("legacy-profile");
          await until(() => additions.length === 2, "the original ordinary addition replays on its own dataset");
          assert.deepEqual(additions[1], savedLegacy);
          assert.equal(session.has(legacyKey), false);
        }
        if (scenario.failStatus) {
          await click("End focused study");
          assert.deepEqual(stops, [{ action: "stop", dataset, request: started.request }]);
          assert.ok(button("Learn new moves"));
        }
        assert.deepEqual(unexpected, []);
      } finally {
        recovery.resolve();
        await act(async () => root.unmount());
        restoreGeometry?.();
        for (const [key, descriptor] of Object.entries(previous)) {
          if (descriptor) Object.defineProperty(globalThis, key, descriptor);
          else delete globalThis[key];
        }
      }
    });
  }
});

test("position rotation wraps after every eligible route, including tied scores", async t => {
  const { selectStudyRoute } = await import("./src/position_study.js");
  const prior = globalThis.document;
  globalThis.document = { hidden: false };
  t.after(() => { if (prior === undefined) delete globalThis.document; else globalThis.document = prior; });
  let lines;
  t.mock.method(globalThis, "fetch", async (path, request) => {
    assert.equal(path, "/api/drill/position");
    const { previous } = JSON.parse(request.body);
    const index = previous ? lines.findIndex(choice => choice.line === previous.line) + 1 : 0;
    if (previous) assert.deepEqual(previous, lines[index - 1]);
    return Response.json({kind:"page", best:lines[index] ?? null, after:null});
  });
  for (const tied of [true, false]) {
    lines = Array.from({length:130}, (_, index) => ({
      line: String(index).padStart(3, "0"), exact:true, score:tied ? "" : String(9999 - index),
    }));
    const recent = new Map();
    const signal = new AbortController().signal;
    for (const expected of [...lines, lines[0]]) {
      const result = await selectStudyRoute({moves:[]}, "review", recent, signal);
      assert.equal(result.line, expected.line);
      recent.set(result.key, result.choice);
    }
  }
});
