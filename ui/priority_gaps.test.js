import assert from "node:assert/strict";
import { createRequire } from "node:module";
import { test } from "node:test";
import { fileURLToPath } from "node:url";
import { Chess } from "chess.js";
import { build } from "esbuild";
import { parseHTML } from "linkedom";
import { act, createElement } from "react";
import { createRoot } from "react-dom/client";

// A transport which acknowledges cancellation frees the retry slot.
// The uncooperative transport has its own repeated-poll regression below.
function settleOnAbort(signal) {
  return new Promise((_, reject) => signal.addEventListener("abort", () => reject(signal.reason), { once: true }));
}

function deferred() {
  let resolve;
  const response = new Promise(done => { resolve = done; });
  return { response, resolve: (value, init) => resolve(Response.json(value, init)) };
}

async function mountPriorityGaps(t, {
  start, list, refreshPriorities, inspect, preview, save, exclusions, scopedRequest, analysis = {}, onComparisonAuthor,
}) {
  const dir = fileURLToPath(new URL(".", import.meta.url));
  const { outputFiles: [bundle] } = await build({
    absWorkingDir: dir, bundle: true, platform: "node",
    stdin: { resolveDir: dir, contents: `
      export { OpeningGaps } from "./src/priority_gaps.jsx";
      export { Notifications } from "./src/notifications.jsx";
      export { renderComparisonEditor } from "./src/edit_opening.jsx";
    ` },
    format: "cjs", external: ["react", "react-dom"], write: false,
  });
  const { document, window } = parseHTML("<html><body><main></main></body></html>");
  window.HTMLElement.prototype.showModal = function () { this.setAttribute("open", ""); };
  window.HTMLElement.prototype.close = function () { this.removeAttribute("open"); };
  let hidden = false;
  Object.defineProperty(document, "hidden", { get: () => hidden });
  const journal = new Map();
  const globals = {
    window, document, IS_REACT_ACT_ENVIRONMENT: true, HTMLElement: window.HTMLElement, Event: window.Event,
    ResizeObserver: class { observe() {} disconnect() {} },
    requestAnimationFrame: handler => setTimeout(handler, 0), cancelAnimationFrame: clearTimeout,
    getComputedStyle: () => ({ display: "block" }),
    navigator: { locks: { request: (_name, options, work) => Promise.resolve().then(() => (work ?? options)({})) } },
    localStorage: { getItem: key => journal.get(key) ?? null,
      setItem: (key, value) => journal.set(key, value), removeItem: key => journal.delete(key) },
  };
  const previous = Object.fromEntries(Object.keys(globals).map(key => [key, Object.getOwnPropertyDescriptor(globalThis, key)]));
  for (const [key, value] of Object.entries(globals)) Object.defineProperty(globalThis, key, { value, configurable: true, writable: true });
  window.matchMedia = () => ({ matches: true, addEventListener() {}, removeEventListener() {} });
  const module = { exports: {} };
  new Function("require", "module", "exports", bundle.text)(createRequire(import.meta.url), module, module.exports);
  const root = createRoot(document.querySelector("main"));
  const denial = { current: null };
  const render = () => root.render(createElement(module.exports.Notifications, null,
    createElement(module.exports.OpeningGaps, { start, onDurableDenial: denial,
      renderEditor: onComparisonAuthor ? (target, handlers) => module.exports.renderComparisonEditor(target, { ...handlers, sounds: { cancel() {}, play() {} }, onAuthor: onComparisonAuthor }) : undefined })));
  const fen = new Chess().fen();
  const gap = (position, moves, destinations) => ({
    position, color: "white", maia: 0.1, encounters: 2, reached_anchor: 4, last_played: "2026-12-10",
    destinations, route: { fen, moves },
  });
  const fixture = {
    status: "ready", dataset: "profile", generation: "current", disclosure_basis: "private-basis", input_version: 1, total: 2,
    gaps: [gap("sicilian", ["e2e4", "c7c5"], [0, 1]), gap("queen", ["d2d4", "d7d5"], [1])],
    summary: [{ color: "white", targets: [
      { id: "a", name: "Italian", base: "a", variant: false },
      { id: "b", name: "My White book", base: "b", variant: false },
    ] }],
  };
  const inspected = [];
  t.mock.method(globalThis, "fetch", async (path, request) => {
    const url = new URL(path, "https://tempo.test");
    const body = request?.body && JSON.parse(request.body);
    const reply = value => Response.json(value);
    const scoped = scopedRequest?.(url, body, request?.signal);
    if (scoped) return scoped;
    switch (url.pathname) {
      case "/api/settings/coverage-defaults": return reply({ dataset: "profile", revision: 0, rules: [] });
      case "/api/context": return reply({ dataset: "profile" });
      case "/api/coverage/priority":
        if (!body) return list(fixture, url, request.signal);
        return refreshPriorities?.(body, request.signal) ?? reply({ status: "preparing" });
      case "/api/coverage/priority/gap": {
        const index = Number(url.searchParams.get("ordinal"));
        inspected.push(index);
        const row = fixture.gaps[index];
        return inspect?.(index, request.signal) ?? reply({ status: "ready", position: row.position,
          route: row.route,
          color: row.color, disclosure_basis: fixture.disclosure_basis });
      }
      case "/api/openings/engine-moves": return new Response(JSON.stringify(analysis.engine?.(body) ?? { status: "unavailable" }) + "\n",
        { headers: { "Content-Type": "application/x-ndjson" } });
      case "/api/openings/similar-moves": return reply(analysis.similar?.(body) ?? { status: "ranked", moves: [] });
      case "/api/openings/maia": return reply({ kind: "ready", probabilities: {} });
      case "/api/openings/explorer": return reply(analysis.rated?.(body) ?? { kind: "needs_token" });
      case "/api/openings/repertoires": return reply([]);
      case "/masters": return reply({ moves: [{ uci: "g1f3", white: 50, draws: 20, black: 30 }] });
      case "/api/coverage/exclusions": return exclusions?.(url, body, request.signal) ?? outsidePage(url, 0, []);
      case "/api/coverage/preview": return preview(body, request.signal);
      case "/api/coverage/save": return save(request);
      default: throw new Error("Unexpected request " + url);
    }
  });
  const button = pattern => [...document.querySelectorAll("button")].find(item => pattern.test(item.textContent.trim()));
  const until = async (check, description) => {
    for (let attempt = 0; attempt < 180; attempt++) {
      const result = check();
      if (result) return result;
      await act(async () => new Promise(resolve => setTimeout(resolve, 20)));
    }
    assert.fail("Missing " + description + " in " + document.body.textContent);
  };
  const waitFor = pattern => until(() => button(pattern), "button " + pattern);
  const click = async pattern => {
    const control = await waitFor(pattern);
    await act(async () => control.click());
  };
  t.after(async () => {
    await act(async () => root.unmount());
    for (const key of Object.keys(globals)) {
      if (previous[key]) Object.defineProperty(globalThis, key, previous[key]);
      else delete globalThis[key];
    }
  });
  await act(async () => render());
  return { button, click, document, fixture, inspected, journal, until, waitFor,
    leave: () => act(async () => root.render(null)),
    reopen: () => act(async () => render()),
    chooseOwner: repertoire => act(async () => {
      const select = document.querySelector("select");
      select.querySelector(`[value="${repertoire}"]`).selected = true;
      select.dispatchEvent(new window.Event("change", { bubbles: true }));
    }),
    visibility: value => act(async () => {
      hidden = value;
      document.dispatchEvent(new window.Event("visibilitychange"));
    }),
  };
}

const previewResult = { command: "accepted-command", new_replies: 1, conflicts: [] };
const saveReceipt = { command: "accepted-command", lines: ["saved-line"] };
const scopedStorage = "tempo-lean-gap-draft-v1:profile";
const priorityStorage = scopedStorage + ".priority";
const readyOutsideHandoff = { status: "ready", san: "e4", target_available: true, targets: [],
  responses: { status: "ready", complete: true, replies: [{ target: "a", san: "d4", outside: false, affected: false }] } };

function outsidePage(url, revision, marks, handoff = readyOutsideHandoff) {
  return Response.json({ dataset: "profile", revision, marks, more: false,
    ...(url.searchParams.has("handoff") ? { handoff } : {}) });
}

test("the board uses the similarity owner's distance limit and requests complete rated results separately", async t => {
  let similarityRequest;
  let ratedRequest;
  const screen = await mountPriorityGaps(t, {
    list: fixture => Response.json(fixture),
    analysis: {
      engine: ({ fen }) => ({ status: "evaluated", depth: 20, lines: new Chess(fen).moves({ verbose: true })
        .map(({ lan }) => ({ first_move: lan, score: { kind: "centipawns", white: lan === "d2d4" ? 40 : 20 } }))
        .sort((a, b) => b.score.white - a.score.white) }),
      similar: body => {
        similarityRequest = body;
        return { status: "ranked", nearby_distance: 7, moves: [{ first_move: "d2d4", distance: 8 }] };
      },
      rated: body => {
        ratedRequest = body;
        return { kind: "ready", complete: true, moves: [] };
      },
    },
  });
  assert.match(screen.document.body.textContent, /Play as White e4 c5Maia 10%/);
  await screen.click(/^e4 c5$/);
  await screen.waitFor(/^Confirm Nf3 and next$/);
  await screen.until(() => ratedRequest, "complete rated request");
  assert.equal(similarityRequest.all_repertoires, true);
  assert.equal(similarityRequest.all_moves, undefined);
  assert.equal(ratedRequest.all_moves, true);
  assert.equal(ratedRequest.all_repertoires, undefined);
  assert.match(screen.document.body.textContent, /Most played move in Masters games/);
});

for (const outcome of ["completed", "interrupted", "manual"]) {
  test(`streamed gap analysis preserves confirmation selection (${outcome})`, async t => {
    let stream;
    let roots;
    let draft;
    const screen = await mountPriorityGaps(t, {
      list: fixture => Response.json(fixture),
      scopedRequest: (url, body) => {
        if (url.pathname !== "/api/openings/engine-moves") return;
        roots = new Chess(body.fen).moves({ verbose: true }).map(move => move.lan);
        return new Response(new ReadableStream({ start: controller => { stream = controller; } }), {
          headers: { "Content-Type": "application/x-ndjson" },
        });
      },
      analysis: {
        similar: () => ({ status: "ranked", nearby_distance: 7,
          moves: [{ first_move: "d2d4", distance: 1 }, { first_move: "b1c3", distance: 2 }] }),
      },
      preview: body => {
        draft = body;
        return Response.json(previewResult);
      },
      save: () => Response.json(saveReceipt),
    });
    const frame = (depth, best) => act(async () => {
      const line = move => ({ first_move: move, score: { kind: "centipawns", white: move === best ? 100 : 0 } });
      stream.enqueue(new TextEncoder().encode(JSON.stringify({
        status: "evaluated", depth, lines: [best, ...roots.filter(move => move !== best)].map(line),
      }) + "\n"));
    });
    const firstCandidate = () => screen.document.querySelector(".analysis-move-row")?.dataset.san;
    await screen.click(/^e4 c5$/);
    await screen.chooseOwner("a");
    await screen.until(() => stream, "Stockfish stream");
    await frame(8, "d2d4");
    assert.match(screen.document.body.textContent, /Stockfish depth 8\/20 · Analyzing/);
    assert.equal(firstCandidate(), "d4");
    assert.equal(screen.button(/^Confirm and next$/)?.disabled, true);
    await frame(10, "b1c3");
    assert.equal(firstCandidate(), "Nc3");
    assert.equal(screen.button(/^Confirm and next$/)?.disabled, true);

    let expected;
    if (outcome === "completed") {
      await frame(20, "b1c3");
      expected = "Nc3";
    } else if (outcome === "interrupted") {
      await act(async () => stream.close());
      assert.match(screen.document.body.textContent, /Stockfish depth 10\/20 · Analysis interrupted/);
      assert.equal(firstCandidate(), "Nc3");
      expected = "Nf3";
    } else {
      await act(async () => screen.document.querySelector('[data-san="d4"]').click());
      expected = "d4";
    }
    const confirm = new RegExp(`^Confirm ${expected} and next$`);
    assert.equal((await screen.waitFor(confirm)).disabled, false);
    await screen.click(confirm);
    await screen.until(() => draft, "save preview");
    assert.match(draft.pgn, new RegExp(`\\b${expected} \\*$`));
  });
}

test("choosing a different save destination preserves the authorized board", async t => {
  const screen = await mountPriorityGaps(t, { list: fixture => Response.json(fixture) });
  await screen.click(/^e4 c5$/);
  await screen.waitFor(/^Confirm Nf3 and next$/);
  assert.ok(screen.document.querySelector(".priority-gap-review > .priority-gap-toolbar"));
  assert.ok(screen.document.querySelector(".priority-gap-review .priority-analysis-workspace"));
  assert.equal(screen.document.querySelector("h2"), null, "active review has no redundant heading");
  assert.equal(screen.button(/^Previous gap$/)?.disabled, true);
  assert.equal(screen.document.querySelector(".priority-gap-destination select").getAttribute("aria-label"), "Save to repertoire");
  await screen.chooseOwner("b");
  assert.match(screen.document.body.textContent, /Gap 1 of 2/);
  assert.equal((await screen.waitFor(/^Confirm Nf3 and next$/)).disabled, false);
  assert.deepEqual(screen.inspected, [0]);
  await act(async () => screen.document.querySelector('[data-san="Nf3"]').click());
  assert.match(screen.document.body.textContent, /1 added plies.*Nf3/);
  await screen.waitFor(/^Return to gap$/);
  await screen.click(/^Return to gap$/);
  assert.equal(screen.button(/^Return to gap$/), undefined);
  assert.equal(screen.button(/^Confirm Nf3 and next$/).disabled, false);
  assert.deepEqual(screen.inspected, [0], "timeline navigation never opens a new gap");
  await screen.click(/^Skip$/);
  assert.match(screen.document.body.textContent, /Gap 2 of 2/);
  assert.deepEqual(screen.inspected, [0, 1]);
  await screen.click(/^Back to list$/);
  assert.ok(screen.button(/^e4 c5$/));
  assert.equal(screen.document.querySelector(".priority-gap-review"), null);
  assert.equal(screen.document.querySelector("h2")?.textContent, "Priority gaps");
});

test("an exact save receipt advances across a page while the routine first-page poll is in flight", async t => {
  const poll = deferred();
  const saves = [];
  let firstPages = 0;
  let pollSignal;
  let previewed;
  const appended = [];
  const screen = await mountPriorityGaps(t, {
    list: (fixture, url, signal) => {
      const offset = url.searchParams.get("offset");
      if (offset) {
        appended.push([offset, url.searchParams.get("generation"), pollSignal.aborted]);
        return Response.json({ ...fixture, gaps: fixture.gaps.slice(Number(offset)) });
      }
      if (++firstPages === 2) {
        pollSignal = signal;
        return poll.response;
      }
      return Response.json({ ...fixture, gaps: fixture.gaps.slice(0, 1) });
    },
    preview: body => {
      previewed = body;
      return Response.json(previewResult);
    },
    save: request => {
      saves.push(request.body);
      return saves.length === 1 ? Response.json({ error: "Response lost" }, { status: 503 }) : Response.json(saveReceipt);
    },
  });
  assert.match(screen.document.body.textContent, /Games 2 of 4 · Last played 2026-12-10/);
  await screen.click(/^e4 c5$/);
  assert.match(screen.document.body.textContent, /Gap 1 of 2/);
  assert.equal((await screen.waitFor(/^Confirm Nf3 and next$/)).disabled, true);
  await screen.chooseOwner("b");
  await screen.click(/^Confirm Nf3 and next$/);
  assert.equal(previewed.priority_repertoire, "b");
  assert.match(previewed.pgn, /e4 c5 2. Nf3/);
  assert.equal(saves.length, 1);
  await screen.until(() => pollSignal, "routine first-page poll");
  assert.equal(pollSignal.aborted, false);
  await screen.click(/^Retry same save$/);
  assert.equal(saves.length, 2);
  assert.equal(saves[0], saves[1]);
  assert.deepEqual(appended, [["1", "current", true]]);
  assert.deepEqual(screen.inspected.at(-1), 1);
  assert.match(screen.document.body.textContent, /Gap 2 of 2/);
  await act(async () => poll.resolve({ ...screen.fixture, disclosure_basis: "obsolete" }));
  assert.match(screen.document.body.textContent, /Gap 2 of 2/);
});

test("a remounted Priority save settles before its report arrives and advances from that receipt", async t => {
  const held = deferred();
  const sent = [];
  const paged = [];
  let remounted = false;
  let release = false;
  const screen = await mountPriorityGaps(t, {
    list: (fixture, url) => {
      const offset = url.searchParams.get("offset");
      if (offset !== null) {
        paged.push([url.searchParams.get("generation"), Number(offset)]);
        return Response.json({ ...fixture, gaps: fixture.gaps.slice(Number(offset)) });
      }
      if (remounted && !release) return held.response;
      return Response.json({ ...fixture, gaps: fixture.gaps.slice(0, 1) });
    },
    preview: () => Response.json(previewResult),
    save: request => {
      sent.push(request.body);
      return sent.length === 1 ? new Response(null, { status: 503 }) : Response.json(saveReceipt);
    },
  });
  await screen.click(/^e4 c5$/);
  await screen.chooseOwner("b");
  await screen.click(/^Confirm Nf3 and next$/);
  await screen.leave();
  remounted = true;
  await screen.reopen();
  assert.equal(screen.button(/^e4 c5$/), undefined);
  await screen.click(/^Retry same save$/);
  assert.deepEqual(sent, [sent[0], sent[0]]);
  assert.equal(screen.journal.has(priorityStorage + ".save"), false);
  assert.equal(JSON.parse(screen.journal.get(priorityStorage + ".saved")).command, saveReceipt.command);
  assert.deepEqual(screen.inspected, [0]);

  release = true;
  await act(async () => held.resolve({ ...screen.fixture, gaps: screen.fixture.gaps.slice(0, 1) }));
  await screen.until(() => screen.document.body.textContent.includes("Gap 2 of 2"), "the next gap after receipt recovery");
  assert.deepEqual(paged, [["current", 1]]);
  assert.deepEqual(screen.inspected, [0, 1]);
  await screen.click(/^Back to list$/);
  assert.equal(screen.button(/^e4 c5$/), undefined);
  assert.ok(screen.button(/^d4 d5$/));
});

test("a replacement Priority mount advances when its observed pending save settles", async t => {
  const delivery = deferred();
  const sent = [];
  const screen = await mountPriorityGaps(t, {
    list: fixture => Response.json(fixture),
    preview: () => Response.json(previewResult),
    save: request => {
      sent.push(request.body);
      return delivery.response;
    },
  });
  await screen.click(/^e4 c5$/);
  await screen.chooseOwner("b");
  await screen.click(/^Confirm Nf3 and next$/);
  await screen.leave();
  await screen.reopen();
  await screen.waitFor(/^Retry same save$/);
  await act(async () => delivery.resolve(saveReceipt));
  await screen.until(() => screen.document.body.textContent.includes("Gap 2 of 2"), "the next gap after the original delivery");
  assert.equal(sent.length, 1);
  assert.equal(screen.button(/^Retry same save$/), undefined);
  assert.deepEqual(screen.inspected, [0, 1]);

  await screen.leave();
  await screen.reopen();
  await screen.waitFor(/^e4 c5$/);
  assert.equal(screen.document.querySelector(".lichess-analysis-link"), null);
  assert.deepEqual(screen.inspected, [0, 1], "a historic acknowledgement must not reopen a board");
});

test("a passive Priority acknowledgement preserves the gap already chosen in this tab", async t => {
  const delivery = deferred();
  const screen = await mountPriorityGaps(t, {
    list: fixture => Response.json(fixture),
    preview: () => Response.json(previewResult),
    save: () => delivery.response,
  });
  await screen.click(/^d4 d5$/);
  await screen.click(/^Confirm Nf3 and next$/);
  await screen.leave();
  await screen.reopen();
  await screen.click(/^e4 c5$/);
  await act(async () => delivery.resolve(saveReceipt));
  assert.equal(screen.button(/^Retry same save$/), undefined);
  assert.match(screen.document.body.textContent, /Gap 1 of 2/);
  assert.deepEqual(screen.inspected, [1, 0]);
  await screen.click(/^Back to list$/);
  assert.ok(screen.button(/^e4 c5$/));
  assert.equal(screen.button(/^d4 d5$/), undefined);
});

test("a recovered Priority receipt seeks its next rank and keeps earlier ranks reachable", async t => {
  const paged = [];
  const route = { fen: new Chess().fen(), moves: ["e2e4", "e7e5"] };
  const gap = index => index >= 34 ? { position: `position-${index}`, color: "white", route,
    destinations: [1], maia: 0.1, encounters: 2 } : { withheld: true };
  const screen = await mountPriorityGaps(t, {
    list: (fixture, url) => {
      const offset = url.searchParams.get("offset");
      if (offset == null) return Response.json({ ...fixture, total: 38, gaps: fixture.gaps.slice(0, 1) });
      paged.push([url.searchParams.get("generation"), Number(offset)]);
      const rows = Array.from({ length: 38 }, (_, index) => gap(index));
      return Response.json({ ...fixture, total: rows.length, gaps: rows.slice(Number(offset), Number(offset) + 30) });
    },
    inspect: index => Response.json({ ...gap(index), status: "ready", disclosure_basis: "private-basis" }),
    save: () => Response.json(saveReceipt),
  });
  screen.journal.set(priorityStorage + ".save", JSON.stringify({
    dataset: "profile", command: saveReceipt.command, draft: { report: "current", gap: 35 },
  }));
  await screen.leave();
  await screen.reopen();
  await screen.click(/^Retry same save$/);
  await screen.until(() => screen.document.body.textContent.includes("Gap 37 of 38"), "the rank after the recovered save");
  assert.deepEqual(paged, [["current", 36]]);
  assert.deepEqual(screen.inspected, [36]);
  await screen.click(/^Previous gap$/);
  await screen.until(() => screen.document.body.textContent.includes("Gap 35 of 38"), "the rank before the accepted gap");
  assert.deepEqual(paged, [["current", 36], ["current", 6]]);
  assert.deepEqual(screen.inspected, [36, 34]);
  await screen.click(/^Back to list$/);
  assert.ok(screen.button(/^e4 c5$/));
});

for (const changed of ["generation", "disclosure"]) {
  test(`a recovered Priority receipt respects a changed ${changed}`, async t => {
    const screen = await mountPriorityGaps(t, {
      list: fixture => Response.json(changed === "generation" ? { ...fixture, generation: "replacement" }
        : { ...fixture, disclosure_basis: "protected", gaps: [fixture.gaps[0], { withheld: true }] }),
      save: () => Response.json(saveReceipt),
    });
    screen.journal.set(priorityStorage + ".save", JSON.stringify({
      dataset: "profile", command: saveReceipt.command, draft: { report: "current", gap: 0 },
    }));
    await screen.leave();
    await screen.reopen();
    await screen.click(/^Retry same save$/);
    assert.equal(screen.button(/^Retry same save$/), undefined);
    if (changed === "generation") {
      await screen.until(() => screen.document.body.textContent.includes("Gap 1 of 2"), "highest fresh rank");
      assert.deepEqual(screen.inspected, [0]);
    } else {
      assert.deepEqual(screen.inspected, []);
      assert.equal(screen.button(/^e4 c5$/), undefined);
      assert.match(screen.document.body.textContent, /Hidden during Study/);
    }
  });
}

for (const code of ["stale_gap", "opening_reply_conflict", "content_over_budget"]) {
  test(`save rejection ${code} leaves the gap and its destinations open`, async t => {
    const previews = [];
    const saves = [];
    const rejection = "The selected repertoire changed. Choose a destination and try again.";
    const screen = await mountPriorityGaps(t, {
      list: fixture => Response.json(fixture),
      preview: draft => {
        previews.push(draft);
        return Response.json({ ...previewResult, command: previews.length === 1 ? "rejected-command" : saveReceipt.command });
      },
      save: request => {
        saves.push(JSON.parse(request.body));
        return saves.length === 1 ? Response.json({ code, error: rejection }, { status: 409 }) : Response.json(saveReceipt);
      },
    });

    await screen.click(/^e4 c5$/);
    await screen.chooseOwner("b");
    await screen.click(/^Confirm Nf3 and next$/);
    assert.equal(screen.document.querySelector('[role="alert"]').textContent, rejection);
    assert.match(screen.document.body.textContent, /Gap 1 of 2/);
    assert.deepEqual(screen.inspected, [0]);
    assert.equal(screen.journal.has(priorityStorage + ".save"), false);
    assert.equal(screen.journal.has(priorityStorage + ".saved"), false);
    const destinations = screen.document.querySelector("select");
    assert.deepEqual([...destinations.querySelectorAll("option")].map(option => option.value), ["a", "b"]);
    assert.equal(destinations.value, "b");

    await screen.chooseOwner("a");
    await screen.click(/^Confirm Nf3 and next$/);
    assert.deepEqual(saves.map(save => [save.command, save.draft.priority_repertoire]), [
      ["rejected-command", "b"], [saveReceipt.command, "a"],
    ]);
    assert.match(screen.document.body.textContent, /Gap 2 of 2/);
    assert.equal(JSON.parse(screen.journal.get(priorityStorage + ".saved")).command, saveReceipt.command);
  });
}

test("hiding clears the disclosed routes and cancels optional deliveries while a journaled save settles", async t => {
  const append = deferred();
  const preview = deferred();
  const save = deferred();
  let appendSignal;
  let previewSignal;
  let saveSignal;
  let previews = 0;
  const storage = priorityStorage;
  const screen = await mountPriorityGaps(t, {
    list: (fixture, url, signal) => {
      if (url.searchParams.has("offset")) {
        appendSignal = signal;
        return append.response;
      }
      return Response.json({ ...fixture, gaps: fixture.gaps.slice(0, 1) });
    },
    preview: (_body, signal) => {
      previewSignal = signal;
      return ++previews === 1 ? preview.response : Response.json(previewResult);
    },
    save: request => {
      saveSignal = request.signal;
      return save.response;
    },
  });
  const retainedDraft = JSON.stringify({ dataset: "profile", report: "scoped-report" });
  screen.journal.set(scopedStorage, retainedDraft);
  await screen.click(/^Show more gaps$/);
  assert.equal(appendSignal.aborted, false);
  await screen.visibility(true);
  assert.equal(appendSignal.aborted, true);
  assert.equal(screen.button(/^e4 c5$/), undefined);
  await act(async () => append.resolve({ ...screen.fixture, gaps: screen.fixture.gaps.slice(1) }));
  assert.equal(screen.button(/^d4 d5$/), undefined);

  await screen.visibility(false);
  await screen.click(/^e4 c5$/);
  await screen.chooseOwner("b");
  await screen.click(/^Confirm Nf3 and next$/);
  assert.ok(screen.document.querySelector(".lichess-analysis-link"));
  assert.equal(previewSignal.aborted, false);
  await screen.visibility(true);
  assert.equal(previewSignal.aborted, true);
  assert.equal(screen.button(/^Back to list$/), undefined);
  assert.equal(screen.document.querySelector(".lichess-analysis-link"), null);
  await act(async () => preview.resolve(previewResult));
  assert.equal(saveSignal, undefined);
  assert.equal(screen.journal.has(storage + ".save"), false);

  await screen.visibility(false);
  await screen.click(/^e4 c5$/);
  await screen.chooseOwner("b");
  await screen.click(/^Confirm Nf3 and next$/);
  assert.equal(JSON.parse(screen.journal.get(storage + ".save")).command, saveReceipt.command);
  await screen.visibility(true);
  assert.equal(saveSignal.aborted, false);
  assert.equal(JSON.parse(screen.journal.get(storage + ".save")).command, saveReceipt.command);
  await act(async () => save.resolve(saveReceipt));
  assert.equal(screen.journal.has(storage + ".save"), false);
  assert.equal(JSON.parse(screen.journal.get(storage + ".saved")).command, saveReceipt.command);
  assert.equal(screen.journal.get(scopedStorage), retainedDraft);
  assert.equal(screen.document.querySelector(".lichess-analysis-link"), null);
});

test("a withheld Priority save conceals the board and preserves the exact command for retry", async t => {
  const sent = [];
  const screen = await mountPriorityGaps(t, {
    list: fixture => Response.json(fixture),
    preview: () => Response.json(previewResult),
    save: request => {
      sent.push(request.body);
      return sent.length > 1 ? Response.json(saveReceipt) : Response.json({
        code: "opening_answer_withheld", error: "This reply is hidden during Study.",
      }, { status: 409 });
    },
  });
  const scopedCommand = JSON.stringify({ dataset: "profile", command: "unrelated", draft: { report: "scoped" } });
  screen.journal.set(scopedStorage + ".save", scopedCommand);
  await screen.click(/^e4 c5$/);
  await screen.chooseOwner("b");
  await screen.click(/^Confirm Nf3 and next$/);
  assert.equal(screen.journal.get(priorityStorage + ".save"), sent[0]);
  assert.equal(screen.document.querySelector(".lichess-analysis-link"), null);
  await screen.click(/^Retry same save$/);
  assert.deepEqual(sent, [sent[0], sent[0]]);
  assert.equal(screen.journal.has(priorityStorage + ".save"), false);
  assert.equal(screen.journal.get(scopedStorage + ".save"), scopedCommand);
});

test("same-profile Priority remount receives a pending save's authoritative denial", async t => {
  const first = Promise.withResolvers();
  const sent = [];
  const screen = await mountPriorityGaps(t, {
    list: fixture => Response.json(fixture),
    preview: () => Response.json(previewResult),
    save: request => {
      sent.push(request.body);
      return sent.length === 1 ? first.promise : Response.json(saveReceipt);
    },
  });
  await screen.click(/^e4 c5$/);
  await screen.chooseOwner("b");
  await screen.click(/^Confirm Nf3 and next$/);
  assert.equal(screen.journal.get(priorityStorage + ".save"), sent[0]);
  await screen.leave();
  await screen.reopen();
  await screen.click(/^e4 c5$/);
  await screen.until(() => screen.document.querySelector(".lichess-analysis-link"), "newly loaded board export");
  await act(async () => first.resolve(Response.json({
    code: "opening_answer_withheld", error: "This reply is hidden during Study.",
  }, { status: 409 })));
  assert.equal(Boolean(screen.document.querySelector(".lichess-analysis-link")), false,
    "the replacement board withdrew its previously available export");
  assert.equal(screen.journal.get(priorityStorage + ".save"), sent[0]);
  await screen.click(/^Retry same save$/);
  assert.deepEqual(sent, [sent[0], sent[0]]);
  assert.equal(screen.journal.has(priorityStorage + ".save"), false);
});

test("a newly prepared generation can show a previously saved position and owner again", async t => {
  let generation = "current";
  const screen = await mountPriorityGaps(t, {
    list: fixture => Response.json({ ...fixture, generation, total: 1,
      gaps: [{ ...fixture.gaps[0], destinations: [1] }] }),
    preview: () => Response.json(previewResult),
    save: () => Response.json(saveReceipt),
  });
  await screen.click(/^e4 c5$/);
  await screen.click(/^Confirm Nf3 and next$/);
  await screen.waitFor(/^Refresh priorities$/);
  assert.equal(screen.button(/^e4 c5$/), undefined);

  generation = "reopened";
  await screen.click(/^Refresh priorities$/);
  await screen.click(/^e4 c5$/);
  assert.match(screen.document.body.textContent, /Gap 1 of 1/);
  assert.equal((await screen.waitFor(/^Confirm Nf3 and next$/)).disabled, false);
});


test("combined coverage shows both sides and an outside move survives a lost receipt and can be restored", async t => {
  const deliveries = [];
  const fen = new Chess().fen();
  const side = (color, targets) => ({ color, targets, maia: { covered: 0.1, open: 0.6, outside: 0.2, ended: 0, unresolved: 0.1 },
    games: { total: 10, covered: 1, open: 6, outside: 2, ended: 1, deviated: 0, unresolved: 0 } });
  let storedMark;
  const screen = await mountPriorityGaps(t, {
    list: fixture => Response.json({ ...fixture, exclusion_revision: 0, summary: [
      side("white", [{ id: "a", name: "Italian", base: "a", variant: false }]),
      side("black", [{ id: "slav", name: "Slav", base: "slav", variant: false }]),
    ], gaps: fixture.gaps.map(row => ({ ...row, destinations: [0] })) }),
    inspect: index => Response.json({
      status: "ready", position: index === 0 ? "sicilian" : "queen",
      route: { fen, moves: index === 0 ? ["e2e4", "c7c5"] : ["d2d4", "d7d5"] },
      color: "white", disclosure_basis: "private-basis",
    }),
    exclusions: (url, body) => {
      if (!body) return outsidePage(url, 1, storedMark ? [storedMark] : []);
      deliveries.push(body);
      if (deliveries.length === 1) return Response.json({ error: "Response lost" }, { status: 503 });
      const { color, movement, target, route } = body;
      storedMark = body.excluded ? { color, movement, target, route } : null;
      return Response.json({ command: body.command, dataset: body.dataset, revision: deliveries.length - 1,
        excluded: body.excluded, movement, target });
    },
  });
  const coverage = screen.document.querySelector('[aria-label="Combined repertoire coverage"]');
  assert.match(coverage.textContent, /White.*Covered 10%.*Outside repertoire 20%.*Black/s);
  await screen.click(/^e4 c5$/);
  await screen.waitFor(/^Confirm Nf3 and next$/);
  await screen.click(/^Review marking 1… c5 outside repertoire$/);
  await screen.click(/^Mark outside selected repertoire$/);
  await screen.waitFor(/^Retry coverage change$/);
  await screen.click(/^Retry coverage change$/);
  assert.deepEqual(deliveries[0], deliveries[1]);
  assert.equal(deliveries[1].target, "a");
  assert.equal(deliveries[1].movement, "c7c5");
  assert.deepEqual(deliveries[1].route, { fen, moves: ["e2e4"] });
  assert.match(screen.document.body.textContent, /Gap 2 of 2/);
  await screen.click(/^Back to list$/);
  await screen.click(/^Outside repertoire moves$/);
  await screen.click(/^Restore to coverage$/);
  assert.equal(deliveries.at(-1).excluded, false);
  assert.deepEqual(deliveries.at(-1).route, deliveries[1].route);
  await screen.until(() => screen.document.body.textContent.includes("No moves marked"), "the restored moves list");
});

test("a held coverage change and a reply save recover their exact receipts independently", async t => {
  const marking = deferred();
  const markRetry = deferred();
  const saving = deferred();
  const saveRetry = deferred();
  const markAttempts = [];
  const saveAttempts = [];
  const previews = [];
  const markJournal = priorityStorage + ".marks.save";
  const saveJournal = priorityStorage + ".save";
  let reportReads = 0;
  let unavailableReport = false;
  t.after(() => act(async () => {
    for (const request of [marking, markRetry, saving, saveRetry]) request.resolve({}, { status: 503 });
  }));
  const screen = await mountPriorityGaps(t, {
    list: fixture => {
      reportReads++;
      return unavailableReport ? new Response(null, { status: 503 }) : Response.json(fixture);
    },
    exclusions: (url, body) => {
      if (!body) return outsidePage(url, 0, []);
      markAttempts.push(body);
      return markAttempts.length === 1 ? marking.response : markRetry.response;
    },
    preview: body => {
      previews.push(body);
      return Response.json(previewResult);
    },
    save: request => {
      saveAttempts.push(request.body);
      return saveAttempts.length === 1 ? saving.response : saveRetry.response;
    },
  });
  await screen.click(/^e4 c5$/);
  await screen.chooseOwner("a");
  await screen.click(/^Review marking 1… c5 outside repertoire$/);
  await screen.click(/^Mark outside selected repertoire$/);
  assert.equal(markAttempts.length, 1);
  assert.deepEqual([markAttempts[0].target, markAttempts[0].movement], ["a", "c7c5"]);
  assert.equal((await screen.waitFor(/^Retry coverage change$/)).disabled, true);
  assert.equal(screen.document.querySelector("select").disabled, false, "held coverage delivery must leave the reply destination editable");
  await screen.chooseOwner("b");
  assert.equal((await screen.waitFor(/^Confirm Nf3 and next$/)).disabled, false);
  await screen.click(/^Confirm Nf3 and next$/);
  assert.equal(previews.length, 1);
  assert.equal(previews[0].priority_repertoire, "b");
  assert.match(previews[0].pgn, /e4 c5 2. Nf3/);
  assert.deepEqual(JSON.parse(saveAttempts[0]), { dataset: "profile", draft: previews[0], command: saveReceipt.command, atomic: true });

  await act(async () => marking.resolve({ error: "Coverage response lost" }, { status: 503 }));
  assert.equal((await screen.waitFor(/^Retry coverage change$/)).disabled, false, "a held reply save must leave the exact coverage retry available");
  await screen.click(/^Retry coverage change$/);
  assert.deepEqual(markAttempts, [markAttempts[0], markAttempts[0]]);
  await act(async () => saving.resolve({ error: "Reply response lost" }, { status: 503 }));
  assert.equal((await screen.waitFor(/^Retry same save$/)).disabled, false);
  await screen.click(/^Retry same save$/);
  assert.deepEqual(saveAttempts, [saveAttempts[0], saveAttempts[0]]);
  assert.equal(screen.journal.get(saveJournal), saveAttempts[0]);
  assert.deepEqual(JSON.parse(screen.journal.get(markJournal)), markAttempts[0]);

  const { command, dataset, excluded, movement, target } = markAttempts[0];
  const readsBeforeReceipt = reportReads;
  unavailableReport = true;
  await act(async () => markRetry.resolve({ command, dataset, revision: 1, excluded, movement, target }));
  unavailableReport = false;
  assert.equal(screen.journal.has(markJournal), false);
  assert.deepEqual(JSON.parse(screen.journal.get(priorityStorage + ".marks.saved")), { command, revision: 1 });
  assert.equal(screen.journal.get(saveJournal), saveAttempts[0]);
  assert.match(screen.document.body.textContent, /Gap 1 of 2/, "a late coverage receipt must preserve the reply being saved");
  assert.equal(reportReads, readsBeforeReceipt, "settling a mark must leave the active board on its existing report poll");
  assert.deepEqual(screen.inspected, [0]);

  await act(async () => saveRetry.resolve(saveReceipt));
  assert.equal(screen.journal.has(saveJournal), false);
  assert.deepEqual(JSON.parse(screen.journal.get(priorityStorage + ".saved")), { command: saveReceipt.command, report: "current" });
  assert.match(screen.document.body.textContent, /Gap 2 of 2/);
  assert.deepEqual(screen.inspected, [0, 1]);
});

test("recovering a lost coverage receipt leaves the reopened board and its draft usable", async t => {
  const retry = deferred();
  const marks = [];
  const previews = [];
  t.after(() => act(async () => retry.resolve({}, { status: 503 })));
  const screen = await mountPriorityGaps(t, {
    list: fixture => Response.json(fixture),
    exclusions: (url, body) => {
      if (!body) return outsidePage(url, 0, []);
      marks.push(body);
      return marks.length === 1 ? Response.json({ error: "Coverage response lost" }, { status: 503 }) : retry.response;
    },
    preview: body => {
      previews.push(body);
      return Response.json(previewResult);
    },
    save: () => Response.json(saveReceipt),
  });
  await screen.click(/^e4 c5$/);
  await screen.chooseOwner("a");
  await screen.click(/^Review marking 1… c5 outside repertoire$/);
  await screen.click(/^Mark outside selected repertoire$/);
  await screen.click(/^Back to list$/);
  await screen.click(/^e4 c5$/);
  assert.equal(screen.document.querySelector("select").disabled, false, "a lost mark response must leave reply authoring available");
  await screen.chooseOwner("b");
  assert.equal((await screen.waitFor(/^Confirm Nf3 and next$/)).disabled, false);
  await screen.click(/^Retry coverage change$/);
  assert.deepEqual(marks, [marks[0], marks[0]]);
  const { command, dataset, excluded, movement, target } = marks[0];
  await act(async () => retry.resolve({ command, dataset, revision: 1, excluded, movement, target }));
  assert.match(screen.document.body.textContent, /Gap 1 of 2/, "the matching rank belongs to a new board visit");
  assert.deepEqual(screen.inspected, [0, 0]);
  await screen.click(/^Confirm Nf3 and next$/);
  assert.equal(previews.length, 1);
  assert.equal(previews[0].priority_repertoire, "b");
  assert.match(screen.document.body.textContent, /Gap 2 of 2/);
});

for (const outside of [true, false]) {
  test(outside ? "opening a repertoire scan from an Outside handoff shows the normal picker"
    : "opening a repertoire scan from a board handoff preserves the addressed route", async t => {
    const route = { fen: new Chess().fen(), moves: [] };
    let priorityReads = 0;
    const screen = await mountPriorityGaps(t, {
      start: outside
        ? { dataset: "profile", outside: { color: "white", target: "a", movement: "e2e4", route } }
        : { dataset: "profile", book: { id: "a", color: "white" }, route },
      list: fixture => { priorityReads++; return Response.json(fixture); },
    });
    if (outside) {
      await screen.waitFor(/^Mark outside selected repertoire$/);
      await screen.click(/^Scan a repertoire$/);
      await screen.waitFor(/^Scan repertoire$/);
      assert.equal(screen.button(/^Scan from board position$/), undefined);
    } else {
      await screen.waitFor(/^Scan from board position$/);
      assert.match(screen.document.body.textContent, /Starting position · white/);
      assert.equal(screen.button(/^Scan repertoire$/), undefined);
    }
    assert.equal(priorityReads, 0);
  });
}

test("a linked scan keeps its draft and exact save through the mark form while suspending scan reads", async t => {
  const board = new Chess();
  const route = { fen: board.fen(), moves: [] };
  board.move("e4");
  board.move("e5");
  const book = { id: "a", color: "white", example_line: "Italian" };
  const report = {
    id: "linked-report", dataset: "profile", disclosure_basis: "current-basis", model: "Maia",
    scan: { repertoire: book.id, color: book.color, variant: "linked", route, through: 10 },
    variant_name: "Linked repertoire", authored: 0, ended: 0, unresolved: 0, conflict: 0, total: 1,
    gaps: [{ fen: board.fen(), moves: ["e2e4", "e7e5"], probability: 0.5 }],
  };
  const address = { kind: "gap", report: report.id, gap: 0 };
  const pgn = "1. e4 1... e5 2. Bc4 *";
  const receipt = { address, command: "linked-save", dataset: report.dataset, draft: "draft-digest", destination: "variant" };
  const save = deferred();
  const scanReads = [];
  const markedReads = [];
  const saves = [];
  let priorityReads = 0;
  const screen = await mountPriorityGaps(t, {
    list: fixture => { priorityReads++; return Response.json(fixture); },
    exclusions: (url, body) => {
      assert.equal(body, undefined);
      markedReads.push(JSON.parse(url.searchParams.get("handoff")));
      return outsidePage(url, 0, [], { ...readyOutsideHandoff, san: "e5",
        targets: [{ id: "linked", name: report.variant_name }] });
    },
    scopedRequest: (url, body) => {
      const reads = {
        "/api/openings/repertoires": [book],
        "/api/openings/repertoires/a/white": book,
        "/api/coverage/variants/a/white": { dataset: report.dataset, variants: [{ id: "linked", name: report.variant_name }] },
        "/api/coverage/linked-report/gaps": report,
      };
      if (reads[url.pathname]) {
        scanReads.push(url.pathname);
        return Response.json(reads[url.pathname]);
      }
      if (url.pathname === "/api/openings/pgn") {
        assert.equal(body.variations, true);
        return Response.json({ main: { ...route, moves: ["e2e4", "e7e5", "f1c4"] }, variations: [] });
      }
      if (url.pathname === "/api/coverage/variants/preview") {
        assert.deepEqual(body, { address, pgn, dataset: report.dataset });
        return Response.json(receipt);
      }
      if (url.pathname === "/api/coverage/variants/save") {
        saves.push(body);
        return save.response;
      }
    },
  });
  screen.journal.set(scopedStorage, JSON.stringify({
    book: "a/white", variant: "linked", variantDataset: report.dataset, report: report.id, index: 0,
  }));
  const editor = () => screen.document.querySelector("textarea");
  const editorText = textarea => textarea.value || textarea.defaultValue;
  const mark = /^Review marking e5 outside repertoire$/;
  const back = /^Back to repertoire scan$/;
  const scanTab = /^Scan a repertoire$/;
  await screen.click(scanTab);
  await screen.click(/^Paste PGN$/);
  const initial = editorText(await screen.until(editor, "linked gap editor"));
  await act(async () => {
    editor().value = pgn;
    editor().dispatchEvent(new screen.document.defaultView.Event("input", { bubbles: true }));
  });
  const readsBeforeMark = scanReads.length;
  const priorityBeforeMark = priorityReads;
  await screen.click(mark);
  await screen.until(() => markedReads.length === 1, "exact mark handoff");
  assert.deepEqual(markedReads[0], {
    color: "white", target: "linked", movement: "e7e5", route: { ...route, moves: ["e2e4"] },
  });
  await screen.visibility(true);
  await screen.visibility(false);
  await screen.until(() => markedReads.length === 2, "mark handoff refresh");
  assert.equal(scanReads.length, readsBeforeMark, "mark view must not load the scan report or picker");
  assert.equal(priorityReads, priorityBeforeMark, "mark view must not load ranked gaps");
  assert.equal(editor(), null);
  await screen.click(back);
  assert.equal(editorText(await screen.until(editor, "restored linked gap editor")), pgn);
  assert.ok(scanReads.slice(readsBeforeMark).includes("/api/coverage/linked-report/gaps"));
  assert.equal(screen.button(/^Scan repertoire$/).disabled, true, "the retained draft still guards a rescan");

  await screen.click(mark);
  assert.equal(screen.button(scanTab).getAttribute("aria-pressed"), "true");
  await screen.click(scanTab);
  assert.equal(editorText(await screen.until(editor, "linked gap editor after selecting the active scan tab")), pgn);

  await screen.click(/^Import PGN branches$/);
  await screen.until(() => screen.button(/^Confirm and next$/) && !screen.button(/^Confirm and next$/).disabled, "validated imported branches");
  await screen.click(/^Confirm and next$/);
  assert.deepEqual(saves, [{ draft: { address, pgn }, command: receipt.command, dataset: report.dataset }]);
  const saveKey = "tempo-lean-variant-save-v1:profile";
  const command = screen.journal.get(saveKey);
  assert.deepEqual(JSON.parse(command), { draft: { address, pgn }, command: receipt.command, expected: receipt });
  await screen.click(mark);
  assert.equal(screen.journal.get(saveKey), command);
  const readsBeforeReceipt = scanReads.length;
  await act(async () => save.resolve(receipt));
  assert.equal(screen.journal.has(saveKey), false);
  assert.deepEqual(JSON.parse(screen.journal.get(saveKey + ".accepted")), receipt);
  assert.equal(scanReads.length, readsBeforeReceipt, "an accepted save must not reopen the scan while marking");
  await screen.click(back);
  assert.equal(screen.journal.has(saveKey), false);
  if (editor()) assert.equal(editorText(editor()), initial);
  assert.equal(screen.button(/^Scan repertoire$/).disabled, false, "the exact receipt clears the submitted draft");
});

for (const throughScan of [false, true]) {
  test(throughScan ? "Priority gaps selects the ranked list after visiting Scan from a Browse mark"
    : "Priority gaps selects the ranked list directly from a Browse mark", async t => {
    const move = { color: "white", target: "a", route: { fen: new Chess().fen(), moves: [] }, movement: "e2e4" };
    const markJournal = priorityStorage + ".marks.save";
    const priority = /^Priority gaps$/;
    const scan = /^Scan a repertoire$/;
    const markedPanel = '[aria-label="Outside repertoire moves"]';
    const deliveries = [];
    const screen = await mountPriorityGaps(t, {
      start: { dataset: "profile", outside: move },
      list: fixture => Response.json(fixture),
      exclusions: (url, body) => {
        if (!body) return outsidePage(url, 0, []);
        deliveries.push(body);
        return deliveries.length === 1 ? new Response(null, { status: 503 }) : Response.json({ ...body, revision: 1 });
      },
    });
    await screen.click(/^Mark outside selected repertoire$/);
    const pending = screen.journal.get(markJournal);
    assert.deepEqual(JSON.parse(pending), deliveries[0]);
    const priorityPressedInOutside = screen.button(priority).getAttribute("aria-pressed");
    if (throughScan) {
      await screen.click(scan);
      await screen.waitFor(/^Scan repertoire$/);
      assert.equal(screen.button(scan).getAttribute("aria-pressed"), "true");
      assert.equal(screen.journal.get(markJournal), pending);
    }

    await screen.click(priority);
    assert.equal(Boolean(screen.document.querySelector(markedPanel)), false, "explicit Priority selection must dismiss the Browse handoff");
    await screen.waitFor(/^e4 c5$/);
    assert.equal(priorityPressedInOutside, "false");
    assert.equal(screen.button(priority).getAttribute("aria-pressed"), "true");
    assert.equal(screen.button(scan).getAttribute("aria-pressed"), "false");
    assert.equal(screen.journal.get(markJournal), pending);
    assert.equal(deliveries.length, 1);
    await screen.click(/^Retry coverage change$/);
    assert.deepEqual(deliveries, [deliveries[0], deliveries[0]]);
    assert.equal(screen.journal.has(markJournal), false);
    assert.deepEqual(JSON.parse(screen.journal.get(priorityStorage + ".marks.saved")),
      { command: deliveries[0].command, revision: 1 });

    await screen.click(/^Outside repertoire moves$/);
    assert.equal(screen.button(/^Mark outside selected repertoire$/), undefined, "the dismissed handoff must stay closed");
    await screen.click(/^Back to priority gaps$/);
    await screen.waitFor(/^e4 c5$/);
    assert.equal(screen.button(priority).getAttribute("aria-pressed"), "true");
  });
}

for (const withheld of [false, true]) {
  test(withheld ? "the addressed gap check hides an active board when its reply becomes protected"
    : "the addressed gap check keeps a valid reply save available during a failed Priority list refresh", async t => {
    const fen = new Chess().fen();
    const route = { fen, moves: ["e2e4", "c7c5"] };
    const stages = [];
    const saves = [];
    let reportReads = 0;
    let gapReads = 0;
    const screen = await mountPriorityGaps(t, {
      list: fixture => reportReads++ === 0 ? Response.json(fixture) : new Response(null, { status: 500 }),
      inspect: () => {
        gapReads++;
        return Response.json(withheld && gapReads > 1 ? { status: "withheld" } : {
          status: "ready", route, position: "sicilian", color: "white", disclosure_basis: "private-basis",
        });
      },
      preview: draft => { stages.push(draft); return Response.json(previewResult); },
      save: request => { saves.push(JSON.parse(request.body)); return Response.json(saveReceipt); },
    });
    await screen.click(/^e4 c5$/);
    await screen.chooseOwner("a");
    await screen.waitFor(/^Confirm Nf3 and next$/);
    await screen.until(() => gapReads > 1, "the narrow board check after ranking became unavailable");
    if (withheld) {
      assert.equal(screen.button(/^Confirm Nf3 and next$/), undefined);
      assert.deepEqual(stages, []);
      assert.deepEqual(saves, []);
    } else {
      await screen.click(/^Confirm Nf3 and next$/);
      assert.equal(stages.length, 1);
      assert.equal(stages[0].priority_repertoire, "a");
      assert.deepEqual(saves, [{ dataset: "profile", draft: stages[0], command: saveReceipt.command, atomic: true }]);
      assert.equal(screen.journal.has(priorityStorage + ".save"), false);
    }
  });
}

test("failed Priority list refreshes allow one addressed recheck to reach its deadline", async t => {
  t.mock.timers.enable({ apis: ["setTimeout"] });
  const advance = ms => act(async () => { t.mock.timers.tick(ms); });
  const confirm = /^Confirm Nf3 and next$/;
  const checks = [];
  let reportReads = 0;
  const screen = await mountPriorityGaps(t, {
    list: fixture => reportReads++ === 0 ? Response.json(fixture) : new Response(null, { status: 500 }),
    inspect: (_index, signal) => {
      checks.push(signal);
      if (checks.length > 1) return settleOnAbort(signal);
    },
  });
  assert.ok(screen.button(/^e4 c5$/));
  await screen.click(/^e4 c5$/);
  await screen.chooseOwner("a");
  await advance(110);
  assert.equal(screen.button(confirm)?.disabled, false);
  assert.equal(checks.length, 1);

  await advance(1690);
  assert.equal(checks.length, 2);
  await advance(1000);
  assert.equal(checks[1].reason?.name, "TimeoutError");
  await advance(300);
  assert.equal(checks.length, 3);
  await advance(500);
  assert.equal(reportReads, 3, "the next ranked poll fails during the addressed retry");
  const interrupted = checks[2].aborted;
  await advance(500);
  assert.ok(!screen.button(confirm), "Confirm disappears when the addressed retry times out");
  assert.equal(interrupted, false, "the ranked poll leaves the addressed retry in flight");
  assert.equal(checks.length, 3);
  assert.equal(checks[2].reason?.name, "TimeoutError");
});

test("Back to list withholds previously ranked gaps after list and board checks fail", async t => {
  t.mock.timers.enable({ apis: ["setTimeout"] });
  const advance = ms => act(async () => { t.mock.timers.tick(ms); });
  let listReads = 0;
  let boardReads = 0;
  const screen = await mountPriorityGaps(t, {
    list: fixture => {
      if (++listReads === 1) return Response.json(fixture);
      if (listReads === 2) return new Response(null, { status: 500 });
      return Response.json({ ...fixture, gaps: [fixture.gaps[0], { withheld: true }], disclosure_basis: "fresh" });
    },
    inspect: () => ++boardReads === 1 ? undefined : new Response(null, { status: 500 }),
  });
  assert.ok(screen.button(/^d4 d5$/));
  await screen.click(/^e4 c5$/);
  await screen.chooseOwner("a");
  await advance(110);
  assert.equal(screen.button(/^Confirm Nf3 and next$/)?.disabled, false);

  await advance(1690);
  assert.ok(!screen.button(/^Confirm Nf3 and next$/));
  const skipDisabled = screen.button(/^Skip$/)?.disabled;
  await screen.click(/^Back to list$/);
  assert.ok(!screen.button(/^d4 d5$/), "Back cannot redisclose a cached row after the ranked read fails");
  assert.ok(!screen.button(/^e4 c5$/));
  assert.equal(skipDisabled, true);
  assert.deepEqual(screen.inspected, [0, 0]);

  await advance(1800);
  assert.ok(screen.button(/^e4 c5$/), "the next successful response restores its disclosed row");
  assert.ok(!screen.button(/^d4 d5$/));
  assert.match(screen.document.body.textContent, /Hidden during Study/);
});

test("an active gap navigates only fresh ranked pages after a same-generation list recovery", async t => {
  t.mock.timers.enable({ apis: ["setTimeout"] });
  const advance = ms => act(async () => { t.mock.timers.tick(ms); });
  let listReads = 0;
  const offsets = [];
  const screen = await mountPriorityGaps(t, {
    list: (fixture, url) => {
      const offset = url.searchParams.get("offset");
      if (offset !== null) {
        offsets.push(offset);
        return Response.json({ ...fixture, gaps: [{ withheld: true }] });
      }
      if (++listReads === 1) return Response.json(fixture);
      if (listReads === 2) return new Response(null, { status: 500 });
      return Response.json({ ...fixture, gaps: fixture.gaps.slice(0, 1) });
    },
  });
  await screen.click(/^e4 c5$/);
  await advance(1800);
  await advance(1800);
  await screen.click(/^Skip$/);
  assert.deepEqual(screen.inspected, [0, 0], "navigation cannot open the old second gap");
  assert.deepEqual(offsets, ["1"], "the recovered list supplies a fresh continuation");
});

test("a recovered ranked disclosure basis revokes a board with an addressed retry in flight", async t => {
  t.mock.timers.enable({ apis: ["setTimeout"] });
  const advance = ms => act(async () => { t.mock.timers.tick(ms); });
  const recheck = deferred();
  const probes = [];
  let listReads = 0;
  const screen = await mountPriorityGaps(t, {
    list: fixture => {
      if (++listReads === 1) return Response.json(fixture);
      if (listReads === 2) return new Response(null, { status: 500 });
      return Response.json({ ...fixture, gaps: [{ withheld: true }, fixture.gaps[1]], disclosure_basis: "fresh" });
    },
    inspect: (_index, signal) => {
      probes.push(signal);
      if (probes.length === 2) return settleOnAbort(signal);
      if (probes.length > 2) return recheck.response;
    },
  });
  await screen.click(/^e4 c5$/);
  await screen.chooseOwner("a");
  await advance(110);
  assert.equal(screen.button(/^Confirm Nf3 and next$/)?.disabled, false);
  await advance(1690);
  await advance(1000);
  await advance(300);
  assert.equal(probes.length, 3);
  assert.equal(probes[2].aborted, false);

  await advance(500);
  assert.ok(!screen.button(/^Confirm Nf3 and next$/));
  assert.equal(probes[2].aborted, true);
  await act(async () => recheck.resolve({ ...screen.fixture.gaps[0], status: "ready", disclosure_basis: "private-basis" }));
  assert.ok(!screen.button(/^Confirm Nf3 and next$/), "the superseded reply cannot restore the board");
  assert.ok(screen.button(/^d4 d5$/));
});

for (const staleRestore of [false, true]) {
  test(staleRestore ? "Outside moves refreshes on a stale restore while Priority is unavailable"
    : "Outside moves refreshes its marked page while Priority is unavailable", async t => {
    let revision = 0;
    let marked;
    let withheld = false;
    let priorityReads = 0;
    let outside = false;
    const reads = [];
    const writes = [];
    const screen = await mountPriorityGaps(t, {
      list: fixture => {
        priorityReads++;
        return outside ? new Response(null, { status: 500 })
          : Response.json({ ...fixture, exclusion_revision: 0 });
      },
      exclusions: (url, body) => {
        if (!body) {
          if (!url.searchParams.has("handoff")) reads.push({ dataset: url.searchParams.get("dataset"), offset: url.searchParams.get("offset") });
          return outsidePage(url, revision, [
            ...(marked ? [marked] : []), ...(withheld ? [null] : []),
          ]);
        }
        writes.push(body);
        if (body.revision !== revision) {
          return Response.json({ code: "stale_gap", error: "Coverage changed." }, { status: 409 });
        }
        const { color, movement, target, route } = body;
        marked = body.excluded ? { color, movement, target, route } : null;
        return Response.json({ command: body.command, dataset: body.dataset, revision: ++revision,
          excluded: body.excluded, movement, target });
      },
    });
    await screen.click(/^e4 c5$/);
    await screen.chooseOwner("a");
    await screen.waitFor(/^Confirm Nf3 and next$/);
    await screen.click(/^Review marking 1… c5 outside repertoire$/);
    await screen.click(/^Mark outside selected repertoire$/);
    await screen.click(/^Back to list$/);
    outside = true;
    const beforeOutside = priorityReads;
    await screen.click(/^Outside repertoire moves$/);
    await screen.waitFor(/^Restore to coverage$/);
    assert.deepEqual(writes.map(body => body.revision), [0]);
    assert.equal(reads.length, 1);

    // A different tab creates another mark whose route is protected by Study.
    withheld = true;
    revision++;
    if (staleRestore) await screen.click(/^Restore to coverage$/);

    await screen.until(() => {
      const section = screen.document.querySelector('[aria-label="Outside repertoire moves"]');
      return section?.textContent.includes("Hidden during Study");
    }, "the updated marked moves page");
    const address = { dataset: "profile", offset: "0" };
    assert.deepEqual(reads, [address, address]);
    assert.equal(priorityReads, beforeOutside);
    assert.deepEqual(writes.map(body => body.revision), staleRestore ? [0, 1] : [0]);
    assert.equal(screen.button(/^Retry coverage change$/), undefined);
    assert.equal(screen.journal.has(priorityStorage + ".marks.save"), false);

    await screen.click(/^Restore to coverage$/);
    assert.equal(writes.at(-1).revision, 2);
    assert.equal(writes.at(-1).excluded, false);
    if (staleRestore) assert.notEqual(writes.at(-1).command, writes.at(-2).command);
    await screen.until(() => reads.length === 3 && !screen.button(/^Restore to coverage$/), "removal of the restored move");
  });
}

for (const fromBrowse of [true, false]) {
  test(fromBrowse ? "Outside moves opened from Browse lists and marks a variant without any Priority read"
    : "Outside moves restores without a Priority read until the Priority view returns", async t => {
    const move = { color: "white", target: "linked", route: { fen: new Chess().fen(), moves: [] }, movement: "e2e4" };
    const admissions = [];
    const writes = [];
    let marked = !fromBrowse;
    let revision = 0;
    let reports = 0;
    let outside = fromBrowse;
    const screen = await mountPriorityGaps(t, {
      start: fromBrowse ? { dataset: "profile", outside: { ...move, target: "a", san: "e4", name: "Old Italian label" } } : undefined,
      list: fixture => {
        reports++;
        return outside ? new Response(null, { status: 500 })
          : Response.json({ ...fixture, stale: fromBrowse, exclusion_revision: revision });
      },
      refreshPriorities: body => {
        admissions.push(body);
        return Response.json({ status: "preparing" });
      },
      exclusions: (url, body) => {
        if (!body) return outsidePage(url, revision, marked ? [{ ...move, target_name: "Italian · Evans" }] : [], {
          ...readyOutsideHandoff, targets: [
            { id: "a", name: "Italian" }, { id: "linked", name: "Italian · Evans" },
          ],
        });
        writes.push(body);
        assert.equal(body.revision, revision);
        marked = body.excluded;
        return Response.json({ command: body.command, dataset: body.dataset, revision: ++revision,
          excluded: body.excluded, movement: body.movement, target: body.target });
      },
    });
    const beforeOutside = fromBrowse ? 0 : reports;
    if (fromBrowse) {
      await screen.waitFor(/^Mark outside selected repertoire$/);
      assert.deepEqual(admissions, [], "direct entry must not start a Priority report");
      await screen.chooseOwner("linked");
      await screen.click(/^Mark outside selected repertoire$/);
      await screen.waitFor(/^Restore to coverage$/);
      assert.match(screen.document.body.textContent, /e4 · white · Italian · Evans/);
      assert.deepEqual(writes.map(body => [body.target, body.movement, body.excluded]), [["linked", "e2e4", true]]);
      assert.equal("target_name" in writes[0], false, "display names are not command input");
      assert.deepEqual(admissions, [], "marking must not admit a forecast");
    } else {
      outside = true;
      await screen.click(/^Outside repertoire moves$/);
      await screen.click(/^Restore to coverage$/);
      await screen.until(() => screen.document.body.textContent.includes("No moves marked"), "the restored moves page");
      assert.deepEqual(writes.map(body => [body.movement, body.excluded]), [["e2e4", false]]);
      assert.deepEqual(admissions, [], "restoring must not admit a forecast");
    }
    assert.equal(reports, beforeOutside, "Outside must not read Priority");
    outside = false;
    await screen.click(/^Back to priority gaps$/);
    await screen.until(() => reports > beforeOutside, "read on return to Priority gaps");
    assert.deepEqual(admissions, [], "navigation may not start preparation");
    await screen.click(/^Refresh priorities$/);
    await screen.until(() => admissions.length > 0, "explicit forecast admission");
    assert.deepEqual(admissions, [{ dataset: "profile" }]);
  });
}

for (const delivery of ["access denial", "dataset mismatch"]) {
  test(`Outside moves keeps a lost receipt journal through ${delivery}`, async t => {
    const move = { color: "white", target: "a", route: { fen: new Chess().fen(), moves: [] }, movement: "e2e4" };
    const markJournal = priorityStorage + ".marks.save";
    const writes = [];
    let receipt;
    const screen = await mountPriorityGaps(t, {
      start: { dataset: "profile", outside: { ...move, san: "e4", name: "Italian" } },
      list: fixture => Response.json(fixture),
      exclusions: (url, body) => {
        if (!body) return outsidePage(url, receipt?.revision ?? 0, receipt ? [move] : []);
        writes.push(body);
        if (writes.length === 1) {
          receipt = { command: body.command, dataset: body.dataset, revision: 1,
            excluded: body.excluded, movement: body.movement, target: body.target };
          return new Response(null, { status: 503 });
        }
        if (writes.length === 2) {
          return delivery === "access denial" ? new Response(null, { status: 403 })
            : Response.json({ code: "stale_dataset", error: "The Tempo dataset changed." }, { status: 409 });
        }
        return Response.json(receipt);
      },
    });
    await screen.click(/^Mark outside selected repertoire$/);
    await screen.waitFor(/^Retry coverage change$/);
    assert.deepEqual(JSON.parse(screen.journal.get(markJournal)), writes[0]);
    await screen.click(/^Retry coverage change$/);
    assert.deepEqual(writes, [writes[0], writes[0]]);
    assert.equal(screen.journal.get(markJournal), JSON.stringify(writes[0]), "rejection must retain the exact journal");
    assert.equal((await screen.waitFor(/^Restore to coverage$/)).disabled, true);

    await screen.click(/^Retry coverage change$/);
    assert.deepEqual(writes, [writes[0], writes[0], writes[0]]);
    assert.equal(screen.journal.has(markJournal), false);
    assert.equal((await screen.waitFor(/^Restore to coverage$/)).disabled, false);
  });
}

test("Outside cancels Priority and keeps the marked page through a same-dataset visibility return", async t => {
  const report = deferred();
  const reopenedReport = deferred();
  const oldPage = deferred();
  const reportReads = [];
  const markedReads = [];
  const mark = {
    color: "white", target: "a", target_name: "Italian", movement: "e2e4",
    route: { fen: new Chess().fen(), moves: [] },
  };
  const screen = await mountPriorityGaps(t, {
    list: (fixture, _url, signal) => {
      reportReads.push(signal);
      if (reportReads.length === 1) return Response.json(fixture);
      return reportReads.length === 2 ? report.response : reopenedReport.response;
    },
    exclusions: (url, _body, signal) => {
      const offset = url.searchParams.get("offset");
      markedReads.push({ offset, signal });
      if (markedReads.length === 3) return oldPage.response;
      return Response.json({ dataset: "profile", revision: 7, more: offset === "0",
        marks: offset === "0" ? [] : markedReads.length === 2 ? [mark] : [null] });
    },
  });
  await screen.until(() => reportReads.length === 2, "in-flight Priority refresh");
  await screen.click(/^Outside repertoire moves$/);
  assert.equal(reportReads[1].aborted, true);
  await act(async () => report.resolve({ ...screen.fixture, disclosure_basis: "obsolete" }));
  await screen.click(/^More marked moves$/);
  await screen.waitFor(/^Restore to coverage$/);
  await screen.until(() => markedReads.length === 3, "in-flight marked page refresh");
  await screen.visibility(true);
  assert.equal(markedReads[2].signal.aborted, true);
  assert.equal(screen.button(/^Restore to coverage$/), undefined);
  await act(async () => oldPage.resolve({ dataset: "profile", revision: 7, marks: [mark] }));
  await screen.visibility(false);
  await screen.until(() => screen.document.body.textContent.includes("Hidden during Study"), "the reauthorized marked page");
  assert.deepEqual(markedReads.map(read => read.offset), ["0", "30", "30", "30"]);
  assert.equal(reportReads.length, 2, "visibility return must keep Priority hidden");
  assert.equal(screen.button(/^Restore to coverage$/), undefined);
  await screen.click(/^Back to priority gaps$/);
  assert.equal(screen.button(/^e4 c5$/), undefined, "old ranked rows wait for fresh disclosure");
  assert.equal(reportReads.length, 3);
  await act(async () => reopenedReport.resolve({
    ...screen.fixture, disclosure_basis: "new", gaps: [{ withheld: true }, screen.fixture.gaps[1]],
  }));
  await screen.waitFor(/^d4 d5$/);
  assert.equal(screen.button(/^e4 c5$/), undefined);
});

test("Outside reauthorizes the exact Browse handoff before redisclosing its move", async t => {
  const move = { color: "white", target: "a", route: { fen: new Chess().fen(), moves: [] }, movement: "e2e4" };
  const requests = [];
  let withheld = false;
  const screen = await mountPriorityGaps(t, {
    start: { dataset: "profile", outside: { ...move, name: "Italian", san: "retained display SAN" } },
    list: () => { throw new Error("Priority is unavailable"); },
    exclusions: (url, body) => {
      if (body) {
        return Response.json({ code: "opening_answer_withheld", error: "Study is protecting this move." }, { status: 409 });
      }
      requests.push(JSON.parse(url.searchParams.get("handoff")));
      return outsidePage(url, 4, [], withheld ? { status: "withheld" } : readyOutsideHandoff);
    },
  });
  await screen.waitFor(/^Mark outside selected repertoire$/);
  assert.deepEqual(requests[0], move);
  assert.equal(screen.document.querySelector("legend")?.textContent, "Mark e4 outside repertoire");
  await screen.visibility(true);
  assert.equal(screen.document.querySelector("legend")?.textContent, undefined);
  withheld = true;
  await screen.visibility(false);
  await screen.until(() => screen.document.body.textContent.includes("Finish the active Study exercise"), "the withheld handoff");
  assert.equal(screen.document.querySelector("legend")?.textContent, undefined);
  assert.equal(screen.button(/^Mark outside selected repertoire$/), undefined);
  assert.match(screen.document.body.textContent, /No moves marked outside repertoire/);
  assert.deepEqual(requests[1], move);

  withheld = false;
  await screen.waitFor(/^Mark outside selected repertoire$/);
  await screen.click(/^Mark outside selected repertoire$/);
  await screen.until(() => requests.includes(null), "a fresh page after clearing the denied handoff");
  assert.equal(screen.document.querySelector("legend")?.textContent, undefined);
  assert.equal(screen.journal.has(priorityStorage + ".marks.save"), false);
  assert.match(screen.document.body.textContent, /Study is protecting this move/);
});

test("Outside clears a selected alternate target when the owning page drops that address", async t => {
  const move = { color: "white", target: "a", route: { fen: new Chess().fen(), moves: [] }, movement: "e2e4" };
  const writes = [];
  let retired = false;
  const screen = await mountPriorityGaps(t, {
    start: { dataset: "profile", outside: { ...move, name: "Italian" } },
    list: () => { throw new Error("Priority is unavailable"); },
    exclusions: (url, body) => {
      if (!body) return outsidePage(url, 4, [], { ...readyOutsideHandoff, targets: retired ? [] : [
        { id: "a", name: "Italian" }, { id: "linked", name: "Evans" },
      ] });
      writes.push(body);
      return Response.json({ command: body.command, dataset: body.dataset, revision: 5,
        excluded: body.excluded, movement: body.movement, target: body.target });
    },
  });
  await screen.waitFor(/^Mark outside selected repertoire$/);
  await screen.chooseOwner("linked");
  retired = true;
  await screen.until(() => !screen.document.querySelector('option[value="linked"]'), "the retired target");
  assert.equal(screen.document.querySelector("select").value, "__choose");
  assert.equal(screen.button(/^Mark outside selected repertoire$/).disabled, true);
  assert.deepEqual(writes, []);
  retired = false;
  await screen.until(() => screen.document.querySelector('option[value="linked"]'), "the returned target");
  assert.equal(screen.document.querySelector("select").value, "__choose");
  assert.equal(screen.button(/^Mark outside selected repertoire$/).disabled, true);
  await screen.chooseOwner("");
  assert.equal((await screen.waitFor(/^Continue to confirmation$/)).getAttribute("aria-haspopup"), "dialog");
  await screen.click(/^Continue to confirmation$/);
  await screen.click(/^Mark outside anyway$/);
  assert.deepEqual(writes.map(body => body.target), [""]);
});

for (const covered of [true, false]) {
  test(covered ? "Browse shows the other book's saved reply and marks the move in Slav"
    : "Browse requires confirmation before marking a move with no saved reply", async t => {
    const route = { fen: new Chess().fen(), moves: [] };
    const writes = [];
    const targets = [{ id: "slav", name: "Slav" }, { id: "sicilian", name: "Sicilian" }];
    const movement = covered ? "e2e4" : "c2c4";
    const screen = await mountPriorityGaps(t, {
      start: { dataset: "profile", outside: { color: "black", target: "slav", route, movement } },
      list: () => { throw new Error("The mark form must never read Priority"); },
      exclusions: (url, body) => {
        if (!body) return outsidePage(url, 9, writes, {
          status: "ready", label: covered ? "1.e4" : "1.c4", target_available: true, targets,
          responses: { status: "ready", complete: true,
            replies: covered ? [{ target: "sicilian", san: "c5", affected: true, outside: false }] : [] },
        });
        writes.push(body);
        return Response.json({ ...body, revision: 10 });
      },
    });
    const action = covered ? /^Mark outside selected repertoire$/ : /^Continue to confirmation$/;
    const control = await screen.waitFor(action);
    if (covered) assert.match(screen.document.body.textContent, /Saved replies remaining at this position.*Sicilian · c5/s);
    else assert.equal(control.getAttribute("aria-haspopup"), "dialog");
    await screen.click(action);
    if (covered) {
      assert.equal(screen.document.querySelector("dialog[open]"), null);
    } else {
      const dialog = screen.document.querySelector("dialog[open]");
      assert.match(dialog?.textContent ?? "", /Exclude 1\.c4 from Priority gaps for Slav only\. Other Black repertoires can still cover it\./);
      assert.match(dialog?.textContent ?? "", /No saved reply is available for 1\.c4 in any Black repertoire\./);
      assert.equal(writes.length, 0, "the first click must not deliver an uncovered mark");
      await act(async () => dialog.querySelector("button").click());
      assert.equal(screen.document.querySelector("dialog[open]"), null);
      assert.equal(writes.length, 0);
      await screen.click(action);
      await screen.click(/^Mark outside anyway$/);
    }
    assert.deepEqual(writes.map(write => [write.target, write.movement, write.revision]), [["slav", movement, 9]]);
  });
}

test("Browse shows the selected repertoire's saved reply when marking a different learner move", async t => {
  const move = { color: "black", target: "sicilian", route: { fen: new Chess().fen(), moves: ["e2e4"] }, movement: "e7e5" };
  const writes = [];
  const screen = await mountPriorityGaps(t, {
    start: { dataset: "profile", outside: move },
    list: () => { throw new Error("The mark form must never read Priority"); },
    exclusions: (url, body) => {
      if (!body) return outsidePage(url, 9, [], {
        status: "ready", label: "1…e5", target_available: true,
        targets: [{ id: "sicilian", name: "Sicilian" }, { id: "open", name: "Open Games" }, { id: "cut", name: "Scandinavian" }],
        responses: { status: "ready", complete: true, replies: [
          { target: "sicilian", san: "c5", affected: false, outside: false },
          { target: "open", san: "e5", affected: true, outside: false },
          { target: "cut", san: "d5", affected: false, outside: true },
        ] },
      });
      writes.push(body);
      return Response.json({ ...body, revision: 10 });
    },
  });
  const action = /^Mark outside selected repertoire$/;
  assert.equal((await screen.waitFor(action)).getAttribute("aria-haspopup"), null);
  assert.match(screen.document.body.textContent, /Saved replies remaining at this position/);
  assert.deepEqual([...screen.document.querySelectorAll("fieldset li")].map(item => item.textContent),
    ["Sicilian · c5", "Open Games · e5"]);
  await screen.click(action);
  assert.equal(screen.document.querySelector("dialog[open]"), null);
  assert.deepEqual(writes.map(write => [write.target, write.movement, write.revision]), [["sicilian", "e7e5", 9]]);
});

test("Outside offers an omitted current start target and removes it when its scope disappears", async t => {
  const move = { color: "white", target: "base", route: { fen: new Chess().fen(), moves: [] }, movement: "e2e4" };
  const writes = [];
  let available = true;
  const screen = await mountPriorityGaps(t, {
    start: { dataset: "profile", outside: { ...move, name: "Italian" } },
    list: () => { throw new Error("Priority is unavailable"); },
    exclusions: (url, body) => {
      if (!body) return outsidePage(url, 4, [], { ...readyOutsideHandoff, target_available: available,
        targets: [{ id: "linked", name: "Evans" }] });
      writes.push(body);
      return Response.json({ command: body.command, dataset: body.dataset, revision: 5,
        excluded: body.excluded, movement: body.movement, target: body.target });
    },
  });
  await screen.waitFor(/^Mark outside selected repertoire$/);
  assert.equal(screen.document.querySelector("select").value, "base");
  available = false;
  await screen.visibility(true);
  await screen.visibility(false);
  await screen.waitFor(/^Mark outside selected repertoire$/);
  assert.equal(Boolean(screen.document.querySelector('option[value="base"]')), false);
  assert.equal(screen.document.querySelector("select").value, "__choose");
  assert.equal(screen.button(/^Mark outside selected repertoire$/).disabled, true);
  assert.deepEqual(writes, []);
  await screen.chooseOwner("linked");
  await screen.click(/^Mark outside selected repertoire$/);
  assert.deepEqual(writes.map(body => body.target), ["linked"]);
});

test("Outside moves can restore at capacity and then mark with the released space", async t => {
  const route = { fen: new Chess().fen(), moves: [] };
  const move = { color: "white", target: "a", target_name: "Italian", route, movement: "e2e4" };
  const markJournal = priorityStorage + ".marks.save";
  const message = "Restore an existing mark before adding another.";
  const writes = [];
  let marked = { ...move, movement: "d2d4" };
  let revision = 5;
  const screen = await mountPriorityGaps(t, {
    start: { dataset: "profile", outside: { ...move, name: "Italian", san: "e4" } },
    list: fixture => Response.json({ ...fixture, exclusion_revision: revision }),
    exclusions: (url, body) => {
      if (!body) return outsidePage(url, revision, marked ? [marked] : []);
      writes.push(body);
      assert.equal(body.revision, revision);
      if (body.excluded && marked) {
        return Response.json({ code: "coverage_exclusion_rejected", error: message }, { status: 422 });
      }
      marked = body.excluded ? move : null;
      return Response.json({ command: body.command, dataset: body.dataset, revision: ++revision,
        excluded: body.excluded, movement: body.movement, target: body.target });
    },
  });
  await screen.click(/^Mark outside selected repertoire$/);
  await screen.until(() => screen.document.querySelector('[role="alert"]')?.textContent === message, "the capacity denial");
  assert.equal(screen.journal.has(markJournal), false, "a definitive capacity denial releases the pending write");
  assert.equal(screen.button(/^Retry coverage change$/), undefined);
  assert.equal((await screen.waitFor(/^Restore to coverage$/)).disabled, false);

  await screen.click(/^Restore to coverage$/);
  await screen.until(() => screen.document.body.textContent.includes("No moves marked"), "the restored moves page");
  await screen.leave();
  await screen.reopen();
  await screen.click(/^Mark outside selected repertoire$/);
  await screen.waitFor(/^Restore to coverage$/);
  assert.match(screen.document.body.textContent, /e4 · white · Italian/);
  assert.deepEqual(writes.map(body => [body.revision, body.movement, body.excluded]), [
    [5, "e2e4", true], [5, "d2d4", false], [6, "e2e4", true],
  ]);
  assert.equal(new Set(writes.map(body => body.command)).size, 3);
  assert.equal(screen.journal.has(markJournal), false);
});

test("Lichess round trip imports and confirms every continuation branch in one addressed save", async t => {
  const fen = new Chess().fen();
  const main = { fen, moves: ["e2e4", "c7c5", "g1f3", "d7d6", "d2d4"] };
  const variation = { fen, moves: ["e2e4", "c7c5", "g1f3", "b8c6", "d2d4"] };
  let submitted;
  let saves = 0;
  const screen = await mountPriorityGaps(t, {
    list: fixture => Response.json(fixture),
    scopedRequest: (url, body) => {
      if (url.pathname === "/api/openings/pgn") {
        assert.equal(body.variations, true);
        return Response.json({ main, variations: [variation] });
      }
    },
    preview: body => { submitted = body; return Response.json({ ...previewResult, new_replies: 3 }); },
    save: () => { saves++; return Response.json(saveReceipt); },
  });
  await screen.click(/^e4 c5$/);
  await screen.chooseOwner("b");
  await act(async () => screen.document.querySelector(".lichess-analysis-link").click());
  await screen.visibility(true);
  assert.equal(screen.document.querySelector("textarea"), null);
  await screen.visibility(false);
  const textarea = await screen.until(() => screen.document.querySelector("textarea"), "restored PGN paste field");
  await act(async () => {
    textarea.value = "1. e4 c5 2. Nf3 d6 (2... Nc6 3. d4) 3. d4 *";
    textarea.dispatchEvent(new screen.document.defaultView.Event("input", { bubbles: true }));
  });
  await screen.click(/^Import PGN branches$/);
  await screen.until(() => screen.document.body.textContent.includes("Draft branches (2)"), "both imported branches");
  await screen.click(/^Show all legal moves$/);
  for (const san of ["Nf6", "Nc3"]) {
    const row = await screen.until(() => screen.document.querySelector(`.analysis-move-row[data-san="${san}"]`), san);
    await act(async () => row.click());
  }
  assert.match(screen.document.body.textContent, /5 added plies/);
  await screen.click(/^Confirm and next$/);
  await screen.until(() => saves === 1, "one durable save");
  assert.equal(submitted.priority_repertoire, "b");
  assert.match(submitted.pgn, /d6/);
  assert.match(submitted.pgn, /\(2\.\.\. Nc6 3\. d4\)/);
  assert.match(submitted.pgn, /3\.\.\. Nf6 4\. Nc3/);
});

test("Lichess import resumes the explored cursor, rejects diverging lead-ins, and preserves existing sibling branches", async t => {
  const board = new Chess();
  const fen = board.fen();
  for (const move of ["e4", "c5", "Nf3"]) board.move(move);
  const endpoint = board.fen();
  const setup = { main: { fen: endpoint, moves: ["d7d6", "d2d4"] }, variations: [{ fen: endpoint, moves: ["e7e6", "d2d4"] }] };
  const diverging = { main: { fen, moves: ["e2e4", "c7c5", "d2d4", "c5d4", "d1d4"] }, variations: [] };
  const held = deferred();
  let heldSignal;
  let reads = 0;
  let submitted;
  let saves = 0;
  const screen = await mountPriorityGaps(t, {
    list: fixture => Response.json(fixture),
    scopedRequest: (url, body, signal) => {
      if (url.pathname !== "/api/openings/pgn") return;
      assert.equal(body.variations, true);
      reads++;
      if (reads === 1) return Response.json(diverging);
      if (reads === 2) { heldSignal = signal; return held.response; }
      return Response.json(setup);
    },
    preview: body => { submitted = body; return Response.json({ ...previewResult, new_replies: 3 }); },
    save: () => { saves++; return Response.json(saveReceipt); },
  });
  const move = async san => {
    let row = screen.document.querySelector(`[data-san="${san}"]`);
    if (!row) {
      const show = screen.button(/^Show all legal moves$/);
      if (show) await act(async () => show.click());
      row = await screen.until(() => screen.document.querySelector(`[data-san="${san}"]`), san);
    }
    await act(async () => row.click());
  };
  const previous = () => act(async () => screen.document.querySelector('button[aria-label="Previous move"]').click());
  const paste = async text => {
    const textarea = await screen.until(() => screen.document.querySelector("textarea"), "PGN paste field");
    await act(async () => {
      textarea.value = text;
      textarea.dispatchEvent(new screen.document.defaultView.Event("input", { bubbles: true }));
    });
  };
  await screen.click(/^e4 c5$/);
  await screen.chooseOwner("b");
  await move("Nf3");
  await move("Nc6");
  await previous();
  // The cursor is now after 2.Nf3, but Nc6 remains a distinct explicit draft.
  await act(async () => screen.document.querySelector(".lichess-analysis-link").click());
  await screen.visibility(true);
  await screen.visibility(false);
  await paste("1. e4 c5 2. d4 cxd4 3. Qxd4 *");
  await screen.click(/^Import PGN branches$/);
  await screen.until(() => screen.document.body.textContent.includes("Every PGN branch must continue the original analysis position"), "divergent export rejected");
  assert.equal(screen.button(/^Confirm and next$/).disabled, true);
  assert.equal(saves, 0);

  await paste(`[SetUp "1"]\n[FEN "${endpoint}"]\n\n2... d6 (2... e6 3. d4) 3. d4 *`);
  await screen.click(/^Import PGN branches$/);
  await screen.until(() => heldSignal, "pending PGN preview");
  await previous();
  assert.equal(heldSignal.aborted, true, "cursor edit aborts an obsolete import delivery");
  await act(async () => held.resolve(setup));
  assert.equal(screen.button(/^Confirm and next$/).disabled, true);
  await screen.click(/^Import PGN branches$/);
  await screen.until(() => screen.document.body.textContent.includes("Draft branches (3)"), "existing sibling and both imported continuations");
  await screen.click(/^Confirm and next$/);
  await screen.until(() => saves === 1, "one durable save of all branches");
  assert.equal(submitted.priority_repertoire, "b");
  assert.match(submitted.pgn, /1\. e4 1\.\.\. c5 2\. Nf3/);
  assert.match(submitted.pgn, /Nc6/);
  assert.match(submitted.pgn, /\(2\.\.\. d6 3\. d4\)/);
  assert.match(submitted.pgn, /\(2\.\.\. e6 3\. d4\)/);
});

test("a confirmed save skips a later rank that the addressed owner identifies as stale", async t => {
  let saved = false;
  let saves = 0;
  const screen = await mountPriorityGaps(t, {
    list: fixture => {
      if (fixture.gaps.length === 2) {
        fixture.gaps.push({ ...fixture.gaps[1], position: "third",
          route: { ...fixture.gaps[1].route, moves: ["c2c4", "e7e5"] } });
        fixture.total = 3;
      }
      return Response.json(fixture);
    },
    inspect: index => index === 1 && saved ? Response.json({
      status: "stale", dataset: "profile", generation: "current", ordinal: 1,
      position: "queen", color: "white", disclosure_basis: "private-basis",
    }) : undefined,
    preview: () => Response.json(previewResult),
    save: () => {
      saved = true;
      saves++;
      return Response.json({ ...saveReceipt, lines: ["main", "variation"] });
    },
  });
  await screen.click(/^e4 c5$/);
  await screen.chooseOwner("b");
  await screen.click(/^Confirm Nf3 and next$/);
  await screen.until(() => screen.document.body.textContent.includes("Gap 3 of 3"), "third gap");
  assert.deepEqual(screen.inspected.slice(0, 3), [0, 1, 2]);
  assert.equal(saves, 1);
  assert.equal(screen.journal.has(priorityStorage + ".save"), false);
  await screen.click(/^Back to list$/);
  assert.equal(screen.button(/^d4 d5$/), undefined);
});

test("a confirmed save skips a stale gap at the end of the loaded page", async t => {
  const offsets = [];
  let saved = false;
  const screen = await mountPriorityGaps(t, {
    list: (fixture, url) => {
      if (fixture.gaps.length === 2) fixture.gaps.push({ ...fixture.gaps[1], position: "third",
        route: { ...fixture.gaps[1].route, moves: ["c2c4", "e7e5"] } });
      const offset = url.searchParams.get("offset");
      if (offset !== null) offsets.push(Number(offset));
      return Response.json({ ...fixture, total: 3, stale: saved, refreshing: saved,
        gaps: offset === null ? fixture.gaps.slice(0, 2) : fixture.gaps.slice(Number(offset)) });
    },
    inspect: index => index === 1 && saved ? Response.json({
      status: "stale", dataset: "profile", generation: "current", ordinal: 1,
      position: "queen", color: "white", disclosure_basis: "private-basis",
    }) : undefined,
    preview: () => Response.json(previewResult),
    save: () => { saved = true; return Response.json(saveReceipt); },
  });
  await screen.click(/^e4 c5$/);
  await screen.chooseOwner("b");
  await screen.click(/^Confirm Nf3 and next$/);
  await screen.until(() => screen.inspected.includes(2), "next page after stale rank");
  assert.deepEqual(offsets, [2]);
  assert.deepEqual(screen.inspected, [0, 1, 2]);
  assert.match(screen.document.body.textContent, /Gap 3 of 3/);
});

test("a confirmed save continues when a requested next page has been replaced", async t => {
  let published = false;
  let replacement;
  const fetched = [];
  const inspected = [];
  const screen = await mountPriorityGaps(t, {
    list: (fixture, url) => {
      if (url.searchParams.has("offset")) {
        fetched.push(url.searchParams.get("generation"));
        published = true;
        return Response.json({ status: "changed", dataset: "profile" });
      }
      if (!published) return Response.json({ ...fixture, gaps: fixture.gaps.slice(0, 1) });
      replacement = { ...fixture, generation: "replacement", total: 1, gaps: [fixture.gaps[1]] };
      return Response.json(replacement);
    },
    scopedRequest: url => {
      if (url.pathname === "/api/coverage/priority/gap" && url.searchParams.get("generation") === "replacement") {
        inspected.push("queen");
        return Response.json({ ...replacement.gaps[0], status: "ready", dataset: "profile",
          generation: "replacement", ordinal: 0, disclosure_basis: replacement.disclosure_basis });
      }
    },
    preview: () => Response.json(previewResult),
    save: () => Response.json(saveReceipt),
  });
  await screen.click(/^e4 c5$/);
  await screen.chooseOwner("b");
  await screen.click(/^Confirm Nf3 and next$/);
  await screen.until(() => inspected.length, "next gap from replacement generation");
  assert.deepEqual(fetched, ["current"]);
  assert.deepEqual(inspected, ["queen"]);
  assert.match(screen.document.body.textContent, /Gap 1 of 1/);
  assert.equal(screen.journal.has(priorityStorage + ".save"), false);
});

for (const publishDuringSkip of [false, true]) test(`Skip ${publishDuringSkip ? "during" : "after"} publication advances past the same position in the new order`, async t => {
  let published = false;
  const inspected = [];
  const screen = await mountPriorityGaps(t, {
    list: (fixture, url) => {
      if (publishDuringSkip && url.searchParams.has("offset")) {
        published = true;
        return Response.json({ status: "changed", dataset: "profile" });
      }
      if (published) return Response.json({ ...fixture, generation: "replacement" });
      return Response.json(publishDuringSkip ? { ...fixture, gaps: fixture.gaps.slice(0, 1) } : fixture);
    },
    scopedRequest: url => {
      if (url.pathname === "/api/coverage/priority/gap" && url.searchParams.get("generation") === "replacement") {
        const ordinal = Number(url.searchParams.get("ordinal"));
        const row = screen.fixture.gaps[ordinal];
        inspected.push(row.position);
        return Response.json({ ...row, status: "ready", dataset: "profile", generation: "replacement", ordinal,
          disclosure_basis: screen.fixture.disclosure_basis });
      }
    },
  });
  await screen.click(/^e4 c5$/);
  await screen.chooseOwner("b");
  await screen.waitFor(/^Confirm Nf3 and next$/);
  if (!publishDuringSkip) {
    published = true;
    await screen.until(() => screen.document.querySelector(".priority-gap-progress")?.textContent === "Gap 1", "replacement list with current board preserved");
  }
  await screen.click(/^Skip$/);
  await screen.until(() => inspected.length, "next distinct position");
  assert.deepEqual(inspected, ["queen"]);
  assert.match(screen.document.body.textContent, /Gap 2 of 2/);
});

for (const currentRankKnown of [true, false]) test(`Previous after publication ${currentRankKnown ? "uses the new rank and preserves the active draft until navigation" : "stays unavailable when the active position is absent"}`, async t => {
  let published = false;
  let replacement;
  const inspected = [];
  const screen = await mountPriorityGaps(t, {
    list: fixture => {
      if (!published) return Response.json(fixture);
      const gaps = currentRankKnown ? [...fixture.gaps].reverse() : fixture.gaps.slice(1);
      replacement = { ...fixture, generation: "replacement", gaps, total: gaps.length };
      return Response.json(replacement);
    },
    scopedRequest: url => {
      if (url.pathname === "/api/coverage/priority/gap" && url.searchParams.get("generation") === "replacement") {
        const ordinal = Number(url.searchParams.get("ordinal"));
        const row = replacement.gaps[ordinal];
        inspected.push(row.position);
        return Response.json({ ...row, status: "ready", dataset: "profile", generation: "replacement", ordinal,
          disclosure_basis: replacement.disclosure_basis });
      }
    },
  });
  await screen.click(/^e4 c5$/);
  await screen.chooseOwner("b");
  await screen.click(/^Show all legal moves$/);
  await act(async () => screen.document.querySelector('.analysis-move-row[data-san="d3"]').click());
  assert.match(screen.document.body.textContent, /1 added plies.*d3/);
  assert.equal(screen.button(/^Previous gap$/).disabled, true);

  published = true;
  await screen.until(() => screen.document.querySelector(".priority-gap-progress")?.textContent === "Gap 1", "replacement list with current board preserved");
  assert.deepEqual(inspected, []);
  assert.match(screen.document.body.textContent, /1 added plies.*d3/);
  assert.equal(screen.button(/^Previous gap$/).disabled, !currentRankKnown);
  if (!currentRankKnown) return;
  await screen.click(/^Previous gap$/);
  await screen.until(() => inspected.length, "previous distinct position in the published order");
  assert.deepEqual(inspected, ["queen"]);
  assert.match(screen.document.body.textContent, /Gap 1 of 2/);
});

test("an obsolete addressed stale response cannot advance another selected gap", async t => {
  const previous = deferred();
  const screen = await mountPriorityGaps(t, {
    list: fixture => Response.json(fixture),
    inspect: index => index === 0 ? previous.response : undefined,
  });
  await screen.click(/^e4 c5$/);
  await screen.until(() => screen.inspected.includes(0), "first inspection");
  await screen.click(/^Skip$/);
  await screen.until(() => screen.document.body.textContent.includes("Gap 2 of 2"), "second gap");
  await act(async () => previous.resolve({
    status: "stale", dataset: "profile", generation: "current", ordinal: 0,
    position: "sicilian", color: "white", disclosure_basis: "private-basis",
  }));
  assert.match(screen.document.body.textContent, /Gap 2 of 2/);
});


test("priority confirmation reports conflicting learner branches even when there are no new replies", async t => {
  let saves = 0;
  const screen = await mountPriorityGaps(t, {
    list: fixture => Response.json(fixture),
    preview: () => Response.json({ command: "conflicted", new_replies: 0, conflicts: [
      {number: 2, proposed: [{reply: "Nf3"}, {reply: "d4"}]} ] }),
    save: () => { saves++; return Response.json(saveReceipt); },
  });
  await screen.click(/^e4 c5$/);
  await screen.chooseOwner("b");
  await screen.click(/^Confirm Nf3 and next$/);
  await screen.until(() => screen.document.body.textContent.includes("proposed Nf3, d4"), "explicit learner conflict");
  assert.match(screen.document.body.textContent, /Resolve the reply/);
  assert.equal(saves, 0);
});

test("Priority polling and visibility cannot request preparation after an input change or refresh", async t => {
  let revision = 1;
  let reads = 0;
  const refreshes = [];
  const screen = await mountPriorityGaps(t, {
    list: fixture => {
      reads++;
      return Response.json({ ...fixture, input_version: revision, stale: revision > 1 });
    },
    refreshPriorities: body => {
      refreshes.push(body);
      return Response.json({ status: "preparing" });
    },
  });
  assert.deepEqual(refreshes, []);
  for (const manual of [false, true]) {
    if (manual) {
      await screen.click(/^Refresh priorities$/);
      await screen.until(() => refreshes.length === 1, "explicit refresh");
    }
    const prior = reads;
    revision++;
    await screen.until(() => reads > prior, "stale priority order");
    await screen.visibility(true);
    await screen.visibility(false);
    await screen.until(() => reads > prior + 1, "read on return");
    assert.deepEqual(refreshes, manual ? [{ dataset: "profile" }] : []);
  }
});

test("Priority saves advance through the prepared order while refresh is held and preserve the next draft when it publishes", async t => {
  const refresh = deferred();
  const saves = [];
  const freshInspections = [];
  let refreshRequests = 0;
  let published = false;
  let replacement;
  const screen = await mountPriorityGaps(t, {
    list: fixture => {
      if (fixture.gaps.length === 2) {
        fixture.gaps.push({ ...fixture.gaps[1], position: "third", route: { ...fixture.gaps[1].route, moves: ["c2c4", "e7e5"] } });
        fixture.gaps.push({ ...fixture.gaps[1], position: "fourth", route: { ...fixture.gaps[1].route, moves: ["g1f3", "d7d5"] } });
        fixture.total = 4;
      }
      if (!saves.length) return Response.json(fixture);
      if (!published) return Response.json({ ...fixture, stale: true, refreshing: refreshRequests > 0 });
      replacement = { ...fixture, generation: "replacement", total: 2, gaps: [fixture.gaps[3], fixture.gaps[2]] };
      return Response.json(replacement);
    },
    refreshPriorities: () => { refreshRequests++; return refresh.response; },
    scopedRequest: url => {
      if (url.pathname === "/api/coverage/priority/gap" && url.searchParams.get("generation") === "replacement") {
        const ordinal = Number(url.searchParams.get("ordinal"));
        const row = replacement.gaps[ordinal];
        freshInspections.push(row.position);
        return Response.json({ status: "ready", dataset: "profile", generation: "replacement", ordinal,
          position: row.position, color: row.color, route: row.route, disclosure_basis: replacement.disclosure_basis });
      }
    },
    preview: draft => Response.json({ ...previewResult, command: `save-${draft.report}-${draft.gap}` }),
    save: request => {
      const command = JSON.parse(request.body);
      assert.equal(command.atomic, true);
      saves.push(command);
      return Response.json({ ...saveReceipt, command: command.command });
    },
  });
  await screen.click(/^e4 c5$/);
  await screen.chooseOwner("b");
  await screen.click(/^Confirm Nf3 and next$/);
  await screen.until(() => refreshRequests === 1, "held priority preparation");
  await screen.until(() => screen.inspected.includes(1), "next addressed gap before preparation finishes");
  await screen.until(() => screen.button(/^Confirm Nf3 and next$/)?.disabled === false, "second gap ready to save");
  await screen.click(/^Confirm Nf3 and next$/);
  await screen.until(() => screen.inspected.includes(2), "third addressed gap while preparation remains held");
  assert.deepEqual(screen.inspected, [0, 1, 2]);
  assert.deepEqual(saves.map(command => command.draft.gap), [0, 1]);
  assert.deepEqual(freshInspections, []);
  await screen.click(/^Show all legal moves$/);
  await act(async () => screen.document.querySelector('.analysis-move-row[data-san="d3"]').click());
  assert.match(screen.document.body.textContent, /1 added plies.*d3/);

  published = true;
  await act(async () => refresh.resolve({ status: "ready" }));
  await screen.until(() => /Gap 3(?! of)/.test(screen.document.querySelector(".priority-gap-progress")?.textContent), "new generation adopted without opening another board");
  assert.deepEqual(freshInspections, []);
  assert.match(screen.document.body.textContent, /1 added plies.*d3/);
  await screen.click(/^Confirm d3 and next$/);
  await screen.until(() => freshInspections.length > 0, "highest new rank after the active draft saves");
  assert.deepEqual(freshInspections, ["fourth"]);
  assert.deepEqual(saves.map(command => [command.draft.report, command.draft.gap]), [["current", 0], ["current", 1], ["current", 2]]);
  assert.match(saves[2].draft.pgn, /c4 1\.\.\. e5 2\. d3/);
  assert.match(screen.document.body.textContent, /Gap 1 of 2/);
  assert.equal(screen.journal.has(priorityStorage + ".save"), false);
});

for (const mode of ["priority", "scan"]) for (const withheld of [false, true]) test(`Nested ${mode} gap comparison reauthorizes its Lichess draft (${withheld ? "withheld" : "authorized"})`, async t => {
  const fen = new Chess().fen();
  const game = new Chess(); game.move("e4"); game.move("e5");
  const similarFen = game.fen();
  const gapGame = new Chess(); gapGame.move("e4"); gapGame.move("c5");
  const origin = { id: "b", color: "white", example_line: "My White book" };
  const comparison = { id: "comparison", color: "white", example_line: "Open Game" };
  const target = { card: "b".repeat(64), version: "opening:1:similar" };
  const line = { kind: "editable", dataset: "profile", id: "comparison-line", name: "Open Game line", ply: 2, start_at: 0,
    repertoire_id: comparison.id, color: "white", revision: 3, route: { fen, moves: ["e2e4", "e7e5", "g1f3", "b8c6"] } };
  const report = { id: "scan-report", dataset: "profile", disclosure_basis: "scan-basis", scan: { repertoire: "b", color: "white", through: 10, route: { fen, moves: [] } },
    model: "Maia", total: 1, gaps: [{ fen: gapGame.fen(), moves: ["e2e4", "c7c5"], probability: 0.5 }], authored: 0, unresolved: 0, ended: 0, conflict: 0 };
  const ranked = { status: "ranked", nearby: [{ target, first_move: "g1f3", san: "Nf3", distance: 3,
    example: { fen: similarFen, position_id: "similar-position" } }] };
  const parent = deferred();
  const nearby = deferred();
  const freshEditor = deferred();
  let editReads = 0;
  let returning = false;
  let parentReads = 0;
  let nestedReads = 0;
  let fixture;
  const handoffs = [];
  const imported = [];
  const screen = await mountPriorityGaps(t, {
    onComparisonAuthor: route => handoffs.push(route),
    list: incoming => { fixture = incoming; if (returning) { parentReads++; return parent.response.then(response => response.clone()); } return Response.json(incoming); },
    scopedRequest: (url, body) => {
      if (url.pathname === "/api/openings/repertoires") return Response.json([origin, comparison]);
      if (url.pathname === "/api/openings/repertoires/b/white") return Response.json(origin);
      if (url.pathname === "/api/coverage/variants/b/white") return Response.json({ dataset: "profile", variants: [] });
      if (url.pathname === "/api/coverage/scan-report/gaps") {
        if (returning) { parentReads++; return parent.response.then(response => response.clone()); }
        return Response.json(report);
      }
      if (url.pathname === "/api/coverage/scan-report/studied") return Response.json({ id: report.id, studied: 0 });
      if (url.pathname === "/api/openings/similar-moves" && body?.nearby) {
        if (body.repertoire_id !== comparison.id) return Response.json({ status: "ranked", nearby: [] });
        if (returning) { nestedReads++; return nearby.response.then(response => response.clone()); }
        return Response.json(ranked);
      }
      if (url.pathname === "/api/openings/consistency/reply") return Response.json({ kind: "empty" });
      if (url.pathname === "/api/openings/pgn") {
        imported.push(body);
        if (imported.length > 1) {
          const endpoint = new Chess(similarFen); endpoint.move("Nf3"); endpoint.move("d6");
          return Response.json({ main: { fen: endpoint.fen(), moves: ["d2d4"] }, variations: [] });
        }
        return Response.json({ main: { fen: similarFen, moves: ["g1f3", "d7d6"] }, variations: [{ fen: similarFen, moves: ["g1f3", "b8c6"] }] });
      }
      if (url.pathname === "/api/openings/edit") {
        assert.equal(url.searchParams.get("card"), target.card);
        assert.equal(url.searchParams.get("dataset"), "profile");
        return ++editReads === 1 ? Response.json(line) : freshEditor.response.then(response => response.clone());
      }
    },
  });
  if (mode === "scan") {
    screen.journal.set(scopedStorage, JSON.stringify({ book: "b/white", report: report.id, index: 0 }));
    await screen.click(/^Scan a repertoire$/);
  } else {
    await screen.click(/^e4 c5$/);
    await screen.chooseOwner("b");
  }
  await screen.click(/^Similar positions$/);
  const option = await screen.until(() => screen.document.querySelector('.opening-nearby option[value="comparison/white"]'), "nested repertoire choice");
  await act(async () => { option.selected = true; option.closest("select").dispatchEvent(new screen.document.defaultView.Event("change", { bubbles: true })); });
  await screen.click(/^Nf3 · Distance 3$/);
  const article = await screen.until(() => screen.document.querySelectorAll('section[aria-label="Compare positions"] article')[1], "similar position");
  const nestedButton = (region, label) => [...region.querySelectorAll("button, a")].find(node => node.textContent.trim() === label);
  await act(async () => nestedButton(article, "Analyze position").click());
  await act(async () => nestedButton(article, "Analyze on Lichess").click());
  await act(async () => {
    const field = article.querySelector("textarea"); field.value = "2. Nf3 d6 (2... Nc6)";
    field.dispatchEvent(new screen.document.defaultView.Event("input", { bubbles: true }));
  });
  returning = true;
  await screen.visibility(true);
  assert.equal(screen.document.querySelector('section[aria-label="Compare positions"]'), null);
  assert.equal(screen.document.querySelector("textarea"), null);
  await screen.visibility(false);
  await screen.until(() => parentReads > 0, "fresh parent gap authorization");
  assert.equal(nestedReads, 0);
  assert.equal(screen.document.querySelector("textarea"), null);
  await act(async () => parent.resolve(mode === "priority" ? fixture : report));
  await screen.until(() => nestedReads > 0, "fresh addressed comparison authorization");
  assert.equal(screen.document.querySelector("textarea"), null);
  await act(async () => nearby.resolve(withheld ? { status: "withheld" } : ranked));
  if (withheld) {
    await screen.until(() => screen.document.body.textContent.includes("hidden during your active Study"), "nested withheld state");
    assert.equal(screen.document.querySelector('section[aria-label="Compare positions"]'), null);
    assert.equal(screen.document.querySelector("textarea"), null);
    return;
  }
  const restored = await screen.until(() => screen.document.querySelector('section[aria-label="Compare positions"] textarea'), "restored nested PGN");
  await act(async () => nestedButton(restored.closest("article"), "Import PGN branches").click());
  assert.deepEqual(imported, [{ pgn: "2. Nf3 d6 (2... Nc6)", variations: true }]);
  await screen.click(/^Edit reply with draft branches$/);
  await screen.click(/^Add imported branches to repertoire$/);
  assert.deepEqual(handoffs, [{ fen, moves: ["e2e4", "e7e5", "g1f3", "d7d6"], variations: [["e2e4", "e7e5", "g1f3", "b8c6"]],
    savedRef: { kind: "edit", dataset: line.dataset, ...target, id: line.id, revision: line.revision },
    start_at: 2, dataset: "profile", color: "white", destination: { id: comparison.id, color: "white", example_line: line.name } }]);

  const editorLink = await screen.until(() => screen.document.querySelector('section[aria-label="Edit repertoire line"] .analysis-pgn a'), "addressed editor Lichess link");
  await act(async () => editorLink.click());
  await act(async () => {
    const field = screen.document.querySelector('section[aria-label="Edit repertoire line"] .analysis-pgn textarea');
    field.value = "3. d4";
    field.dispatchEvent(new screen.document.defaultView.Event("input", { bubbles: true }));
  });
  await screen.visibility(true);
  assert.equal(screen.document.querySelector('section[aria-label="Edit repertoire line"]'), null);
  await screen.visibility(false);
  await screen.until(() => editReads > 1, "fresh addressed editor witness");
  assert.equal(screen.document.querySelector('section[aria-label="Edit repertoire line"] .analysis-pgn textarea'), null);
  await act(async () => freshEditor.resolve(line));
  const editorPaste = await screen.until(() => screen.document.querySelector('section[aria-label="Edit repertoire line"] .analysis-pgn textarea'), "restored editor paste");
  await act(async () => nestedButton(editorPaste.closest('section[aria-label="Edit repertoire line"]'), "Import PGN branches").click());
  assert.equal(imported.at(-1).pgn, "3. d4");
});

const e4Rule = { color: "white", moves: ["e2e4"], target: "a", variant: null };

for (const [label, destination, rules, expected] of [
  ["ambiguous line", null, [e4Rule], "a"],
  ["unique existing match", "b", [e4Rule], "b"],
  ["longest line", null, [e4Rule, { ...e4Rule, target: "b", moves: ["e2e4", "c7c5"] }], "b"],
  ["ineligible specific default", null, [e4Rule, { ...e4Rule, target: "gone", moves: ["e2e4", "c7c5"] }], "a"],
  ["other side and different opening", null, [{ ...e4Rule, color: "black" }, { ...e4Rule, moves: ["d2d4"] }], ""],
  ["unavailable settings", "b", null, "b"],
]) {
  test("coverage defaults through Priority preview and save: " + label, async t => {
    let preview, saved;
    const screen = await mountPriorityGaps(t, {
      list: fixture => {
        fixture.gaps[0].destination = destination;
        fixture.summary[0].targets[0].name = "Renamed book";
        return Response.json(fixture);
      },
      scopedRequest: url => url.pathname === "/api/settings/coverage-defaults"
        ? rules ? Response.json({ dataset: "profile", revision: 1, rules }) : new Response("", { status: 503 })
        : undefined,
      preview: body => { preview = body; return Response.json(previewResult); },
      save: request => { saved = JSON.parse(request.body); return Response.json(saveReceipt); },
    });
    await screen.click(/^e4 c5$/);
    const confirm = await screen.waitFor(/^Confirm Nf3 and next$/);
    assert.equal(confirm.disabled, !expected);
    if (!expected) return;
    if (destination) assert.match(screen.document.body.textContent, /Existing repertoire match/);
    else assert.match(screen.document.body.textContent, /Default for 1.e4/);
    await screen.click(/^Confirm Nf3 and next$/);
    await screen.until(() => saved, "saved command");
    assert.equal(preview.priority_repertoire, expected);
    assert.equal(saved.draft.priority_repertoire, expected);
  });
}

test("coverage defaults shortcut shortens a recorded line and preserves a manual choice", async t => {
  const late = deferred();
  let change;
  const screen = await mountPriorityGaps(t, {
    list: fixture => Response.json(fixture),
    scopedRequest: (url, body) => {
      if (url.pathname !== "/api/settings/coverage-defaults") return;
      if (!body) return late.response;
      change = body;
      return Response.json({ dataset: "profile", revision: 2, rules: [body.rule] });
    },
  });
  await screen.click(/^e4 c5$/);
  await screen.chooseOwner("b");
  await act(async () => late.resolve({ dataset: "profile", revision: 1, rules: [e4Rule] }));
  await screen.click(/^Make default for this line$/);
  const select = screen.document.querySelector(".coverage-default-shortcut select");
  await act(async () => {
    select.querySelector('[value="1"]').selected = true;
    select.dispatchEvent(new window.Event("change", { bubbles: true }));
  });
  await screen.click(/^Replace default · My White book$/);
  assert.deepEqual(change, { dataset: "profile", revision: 1, index: 0, rule: { ...e4Rule, target: "b" } });
  assert.match(screen.document.body.textContent, /Saved default for 1.e4/);
});

test("coverage defaults can retry an unavailable read before choosing a repertoire", async t => {
  let reads = 0;
  const screen = await mountPriorityGaps(t, {
    list: fixture => Response.json(fixture),
    scopedRequest: url => {
      if (url.pathname !== "/api/settings/coverage-defaults") return;
      reads++;
      return reads === 1 ? new Response("", { status: 503 })
        : Response.json({ dataset: "profile", revision: 0, rules: [e4Rule] });
    },
  });
  await screen.click(/^e4 c5$/);
  assert.equal((await screen.waitFor(/^Confirm Nf3 and next$/)).disabled, true);
  assert.ok(screen.button(/^Reload defaults$/), "empty picker needs a retry");
  await screen.click(/^Reload defaults$/);
  assert.equal(reads, 2);
  assert.match(screen.document.body.textContent, /Default for 1.e4/);
  assert.equal(screen.button(/^Confirm Nf3 and next$/).disabled, false);
});

test("Black coverage defaults match an eligible linked destination by stable base and variant", async t => {
  const screen = await mountPriorityGaps(t, {
    list: fixture => {
      fixture.summary[0].color = "black";
      fixture.summary[0].targets[1] = { base: "a", id: "v", name: "Linked", variant: true };
      fixture.gaps = [{ ...fixture.gaps[0], color: "black", route: { fen: new Chess().fen(), moves: ["e2e4"] } }];
      return Response.json({ ...fixture, total: 1 });
    },
    scopedRequest: url => url.pathname === "/api/settings/coverage-defaults"
      ? Response.json({ dataset: "profile", revision: 1, rules: [{ ...e4Rule, color: "black", variant: "v" }] }) : undefined,
  });
  await screen.click(/^e4$/);
  assert.match(screen.document.body.textContent, /Default for 1.e4/);
  assert.equal(screen.document.querySelector('[aria-label="Save to repertoire"]').title, "Linked");
});

test("manual override of a coverage default survives a lost save and changed preference", async t => {
  const saves = [];
  let target = "a";
  const screen = await mountPriorityGaps(t, {
    list: fixture => Response.json(fixture),
    scopedRequest: url => url.pathname === "/api/settings/coverage-defaults"
      ? Response.json({ dataset: "profile", revision: 1, rules: [{ ...e4Rule, target }] }) : undefined,
    preview: () => Response.json(previewResult),
    save: request => {
      saves.push(request.body);
      return saves.length === 1 ? Response.json({ error: "Response lost" }, { status: 503 }) : Response.json(saveReceipt);
    },
  });
  await screen.click(/^e4 c5$/);
  assert.match(screen.document.body.textContent, /Default for 1.e4/);
  await screen.chooseOwner("b");
  await screen.click(/^Confirm Nf3 and next$/);
  assert.equal(JSON.parse(saves[0]).draft.priority_repertoire, "b");
  target = "removed";
  await screen.leave();
  await screen.reopen();
  await screen.click(/^Retry same save$/);
  assert.deepEqual(saves, [saves[0], saves[0]]);
});

test("coverage defaults survive a late refresh failure after a shortcut save on the next gap", async t => {
  const refresh = deferred();
  let reads = 0;
  const screen = await mountPriorityGaps(t, {
    list: fixture => {
      fixture.gaps[1].route.moves = ["e2e4", "c7c5", "g1f3", "d7d6"];
      fixture.gaps[1].destinations = [0, 1];
      return Response.json(fixture);
    },
    scopedRequest: (url, body) => {
      if (url.pathname !== "/api/settings/coverage-defaults") return;
      if (body) return Response.json({ dataset: "profile", revision: 2, rules: [body.rule] });
      if (++reads === 1) return Response.json({ dataset: "profile", revision: 1, rules: [e4Rule] });
      return refresh.response;
    },
  });
  await screen.visibility(true);
  await screen.visibility(false);
  assert.equal(reads, 2);
  await screen.click(/^e4 c5$/);
  await screen.chooseOwner("b");
  await screen.click(/^Make default for this line$/);
  await screen.click(/^Save default · My White book$/);
  assert.match(screen.document.body.textContent, /Saved default for 1.e4 c5/);
  await act(async () => refresh.resolve({}, { status: 503 }));
  await screen.click(/^Skip$/);
  assert.match(screen.document.body.textContent, /Gap 2 of 2/);
  assert.match(screen.document.body.textContent, /Default for 1.e4 c5/);
  assert.equal(screen.document.querySelector(".priority-gap-destination select").value, "b");
  assert.equal(reads, 2);
});
test("a held Priority gap delivery survives repeated failed polls without duplicate physical reads", async t => {
  t.mock.timers.enable({ apis: ["setTimeout"] });
  const advance = ms => act(async () => { t.mock.timers.tick(ms); });
  const held = deferred();
  let lists = 0;
  const signals = [];
  const screen = await mountPriorityGaps(t, {
    list: fixture => lists++ === 0 ? Response.json(fixture) : new Response(null, { status: 500 }),
    inspect: (_index, signal) => {
      signals.push(signal);
      if (signals.length > 1) return held.response;
    },
  });
  await screen.click(/^e4 c5$/);
  await screen.chooseOwner("a");
  await advance(110);
  assert.equal(screen.button(/^Confirm Nf3 and next$/)?.disabled, false);
  await advance(1690);
  for (let i = 0; i < 4; i++) {
    await advance(1000);
    await advance(300);
    await advance(500);
  }
  assert.ok(lists >= 4);
  assert.equal(signals[1].reason.name, "TimeoutError");
  assert.equal(signals.length, 2, "an expired UI deadline cannot free a physical request");
  assert.ok(!screen.button(/^Confirm Nf3 and next$/));
  await act(async () => held.resolve({ status: "withheld" }));
  await advance(1800);
  assert.ok(signals.length > 2, "the next poll can deliver after physical settlement");
});
