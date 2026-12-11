import assert from "node:assert/strict";
import { createRequire } from "node:module";
import { test } from "node:test";
import { fileURLToPath } from "node:url";
import { Chess } from "chess.js";
import { build } from "esbuild";
import { parseHTML } from "linkedom";
import { act, createElement } from "react";
import { createRoot } from "react-dom/client";

function deferred() {
  let resolve;
  const response = new Promise(done => { resolve = done; });
  return { response, resolve: value => resolve(Response.json(value)) };
}

async function mountPriorityGaps(t, { list, inspect, preview, save, analysis = {} }) {
  const dir = fileURLToPath(new URL(".", import.meta.url));
  const { outputFiles: [bundle] } = await build({
    absWorkingDir: dir, entryPoints: ["src/priority_gaps.jsx"], bundle: true, platform: "node",
    format: "cjs", external: ["react", "react-dom"], write: false,
  });
  const { document, window } = parseHTML("<html><body><main></main></body></html>");
  let hidden = false;
  Object.defineProperty(document, "hidden", { get: () => hidden });
  const journal = new Map();
  const globals = {
    window, document, IS_REACT_ACT_ENVIRONMENT: true, HTMLElement: window.HTMLElement, Event: window.Event,
    ResizeObserver: class { observe() {} disconnect() {} },
    requestAnimationFrame: handler => setTimeout(handler, 0), cancelAnimationFrame: clearTimeout,
    getComputedStyle: () => ({ display: "block" }),
    navigator: { locks: { request: (_name, work) => Promise.resolve().then(work) } },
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
  const render = () => root.render(createElement(module.exports.OpeningGaps, { onDurableDenial: denial }));
  const fen = new Chess().fen();
  const gap = (position, moves, books) => ({
    position, color: "white", maia: 0.1, encounters: 2, reached_anchor: 4, ranking_repertoire: books[0],
    owners: books.map(repertoire => ({ repertoire, lead_in: { fen, moves } })),
  });
  const fixture = {
    status: "ready", dataset: "profile", generation: "current", disclosure_basis: "private-basis", input_version: 1, total: 2,
    gaps: [gap("sicilian", ["e2e4", "c7c5"], ["a", "b"]), gap("queen", ["d2d4", "d7d5"], ["b"])],
    summary: [{ repertoire: "a", name: "Italian" }, { repertoire: "b", name: "My White book" }],
  };
  const inspected = [];
  t.mock.method(globalThis, "fetch", async (path, request) => {
    const url = new URL(path, "https://tempo.test");
    const body = request?.body && JSON.parse(request.body);
    const reply = value => Response.json(value);
    switch (url.pathname) {
      case "/api/context": return reply({ dataset: "profile" });
      case "/api/coverage/priority": return body ? reply({ status: "preparing" }) : list(fixture, url, request.signal);
      case "/api/coverage/priority/gap": {
        const index = Number(url.searchParams.get("ordinal"));
        const repertoire = url.searchParams.get("repertoire");
        inspected.push([index, repertoire]);
        const row = fixture.gaps[index];
        return inspect?.(index, repertoire) ?? reply({ status: "ready", position: row.position, repertoire,
          route: row.owners.find(owner => owner.repertoire === repertoire).lead_in,
          color: row.color, disclosure_basis: fixture.disclosure_basis });
      }
      case "/api/openings/engine-moves": return reply(analysis.engine?.(body) ?? { status: "unavailable" });
      case "/api/openings/similar-moves": return reply(analysis.similar?.(body) ?? { status: "ranked", moves: [] });
      case "/api/openings/maia": return reply({ kind: "ready", probabilities: {} });
      case "/api/openings/explorer": return reply(analysis.rated?.(body) ?? { kind: "needs_token" });
      case "/masters": return reply({ moves: [{ uci: "g1f3", white: 50, draws: 20, black: 30 }] });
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

test("the board uses the similarity owner's distance limit and requests complete rated results separately", async t => {
  let similarityRequest;
  let ratedRequest;
  const screen = await mountPriorityGaps(t, {
    list: fixture => Response.json(fixture),
    analysis: {
      engine: ({ fen }) => ({ status: "evaluated", lines: new Chess(fen).moves({ verbose: true })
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
  assert.match(screen.document.body.textContent, /Ranked using Italian/);
  await screen.click(/^e4 c5$/);
  await screen.waitFor(/^Confirm Nf3 and next$/);
  await screen.until(() => ratedRequest, "complete rated request");
  assert.equal(similarityRequest.all_repertoires, true);
  assert.equal(similarityRequest.all_moves, undefined);
  assert.equal(ratedRequest.all_moves, true);
  assert.equal(ratedRequest.all_repertoires, undefined);
  assert.match(screen.document.body.textContent, /Most played move in Masters games/);
});

test("a stale addressed destination leaves another repertoire available on the same gap", async t => {
  const stale = "The selected gap is no longer open in this repertoire.";
  const screen = await mountPriorityGaps(t, {
    list: fixture => Response.json(fixture),
    inspect: (index, repertoire) => {
      if (index === 0 && repertoire === "b") return Response.json({ code: "stale_gap", error: stale }, { status: 409 });
    },
  });

  await screen.click(/^e4 c5$/);
  await screen.waitFor(/^Confirm Nf3 and next$/);
  await screen.chooseOwner("b");
  assert.match(screen.document.body.textContent, /Gap 1 of 2/);
  assert.equal(screen.document.querySelector('[role="alert"]').textContent, stale);
  assert.deepEqual(screen.inspected, [[0, "a"], [0, "b"]]);
  assert.equal(screen.document.querySelector("select").disabled, false);
  assert.equal(screen.button(/^Back to list$/).disabled, false);
  assert.equal(screen.button(/^Skip$/).disabled, false);
  assert.equal(screen.button(/^Confirm Nf3 and next$/), undefined);

  await screen.chooseOwner("a");
  assert.equal((await screen.waitFor(/^Confirm Nf3 and next$/)).disabled, false);
  assert.equal(screen.document.querySelector('[role="alert"]'), null);
  assert.deepEqual(screen.inspected, [[0, "a"], [0, "b"], [0, "a"]]);
  await screen.click(/^Skip$/);
  assert.match(screen.document.body.textContent, /Gap 2 of 2/);
  await screen.click(/^Back to list$/);
  assert.ok(screen.button(/^e4 c5$/));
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
  assert.match(screen.document.body.textContent, /Games 2 of 4/);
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
  assert.deepEqual(screen.inspected.at(-1), [1, "b"]);
  assert.match(screen.document.body.textContent, /Gap 2 of 2/);
  await act(async () => poll.resolve({ ...screen.fixture, disclosure_basis: "obsolete" }));
  assert.match(screen.document.body.textContent, /Gap 2 of 2/);
});

for (const code of ["stale_gap", "opening_reply_conflict"]) {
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
    assert.deepEqual(screen.inspected, [[0, "a"], [0, "b"]]);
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
      gaps: [{ ...fixture.gaps[0], owners: fixture.gaps[0].owners.slice(1) }] }),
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
