import assert from "node:assert/strict";
import { createRequire } from "node:module";
import { test } from "node:test";
import { fileURLToPath } from "node:url";
import { build } from "esbuild";
import { parseHTML } from "linkedom";
import { act, createElement } from "react";
import { createRoot } from "react-dom/client";

async function coverageView(values) {
  const directory = fileURLToPath(new URL(".", import.meta.url));
  const { outputFiles: [bundle] } = await build({
    stdin: { contents: 'export { Gaps } from "./src/gaps.jsx"; export { Notifications } from "./src/notifications.jsx";', resolveDir: directory },
    bundle: true, platform: "node", format: "cjs", external: ["react", "react-dom"], write: false,
  });
  const module = { exports: {} };
  new Function("require", "module", "exports", bundle.text)(createRequire(import.meta.url), module, module.exports);
  const { Gaps, Notifications } = module.exports;
  const previous = Object.getOwnPropertyDescriptors(globalThis);
  const { document, window } = parseHTML("<html><body><main></main></body></html>");
  window.matchMedia = () => ({ matches: true });
  let hidden = false;
  Object.defineProperty(document, "hidden", { get: () => hidden });
  Object.assign(globalThis, { document, window, IS_REACT_ACT_ENVIRONMENT: true });
  const boardGlobals = {
    requestAnimationFrame: callback => setTimeout(callback, 0),
    cancelAnimationFrame: clearTimeout,
    getComputedStyle: () => ({ getPropertyValue: () => "" }),
    ResizeObserver: class { observe() {} disconnect() {} },
  };
  Object.assign(globalThis, boardGlobals);
  Object.defineProperty(globalThis, "localStorage", { configurable: true, value: {
    getItem: key => values.get(key) ?? null,
    setItem: (key, value) => values.set(key, value),
    removeItem: key => values.delete(key),
  } });
  Object.defineProperty(globalThis, "navigator", { configurable: true, value: {
    locks: { request: async (_, options, callback) => (callback ?? options)({}) },
  } });
  const root = createRoot(document.querySelector("main"));
  const button = title => [...document.querySelectorAll("button")].find(row => row.textContent.trim() === title);
  const click = title => act(async () => {
    assert.equal(button(title)?.disabled, false, title + ": " + document.body.textContent);
    button(title).click();
  });
  return {
    document, window, button, click,
    setHidden(value) { hidden = value; },
    render: () => act(async () => root.render(createElement(Notifications, null, createElement(Gaps)))),
    async unmount() {
      await act(async () => root.unmount());
      for (const key of ["document", "window", "localStorage", "navigator", "IS_REACT_ACT_ENVIRONMENT", ...Object.keys(boardGlobals)]) {
        if (previous[key]) Object.defineProperty(globalThis, key, previous[key]);
        else delete globalThis[key];
      }
    },
  };
}

test("mounted Coverage parks predecessor work and retries it only in its confirmed dataset", async t => {
  const journal = "tempo-lean-gap-draft-v1";
  const pending = { report: "old-report", command: "old-order" };
  const predecessor = JSON.stringify(pending);
  const values = new Map([[journal + ".apply", predecessor]]);
  const draft = JSON.stringify({ book: "italian/white", line: "1. e4", through: 8, report: "b-report", index: 30 });
  values.set(journal + ":B", draft);
  const view = await coverageView(values);
  const { document, window, button, click } = view;
  let dataset = "B";
  const mutations = [];
  const scans = [];
  let heldProof = null;
  let heldFirstPage = null;
  let reportUnavailable = false;
  let reportFailures = 0;
  let pickerUnavailable = true;
  let pickerFailures = 0;
  let repertoireName = "Italian";
  let foreignPage = true;
  let wrongScanReport = false;
  const gapPageReads = [];
  let saveReceipt = null;
  let saveWithheld = false;
  const saveDeliveries = [];
  const gap = { fen: "rnbqkbnr/pppp1ppp/8/4p3/4P3/8/PPPP1PPP/RNBQKBNR w KQkq - 0 2",
    moves: ["e2e4", "e7e5"], probability: 0.5 };
  const report = id => ({
    id, dataset, ...(dataset === "A" ? { verified_dataset: "A" } : {}),
    scan: { repertoire: "italian", color: "white", through: 10, route: {
      fen: "rnbqkbnr/pppppppp/8/8/8/8/PPPPPPPP/RNBQKBNR w KQkq - 0 1", moves: [],
    } },
    model: "Maia", total: id === "b-report" ? 31 : 0,
    gaps: id === "b-report" ? [{ withheld: true, probability: gap.probability }, ...Array(29).fill(gap)] : [],
    authored: 0, unresolved: 0, ended: 0, conflict: 0,
  });
  t.mock.method(globalThis, "fetch", async (path, request) => {
    if (path === "/api/context") return Response.json({ dataset });
    if (path === "/api/openings/repertoires?dataset=" + dataset ||
        path === "/api/openings/repertoires/italian/white?dataset=" + dataset) {
      if (path.includes("/italian/")) {
        return Response.json({ id: "italian", color: "white", example_line: repertoireName });
      }
      if (pickerUnavailable) {
        pickerFailures++;
        return Response.json({ error: "Picker unavailable", code: "view_unavailable" }, { status: 503 });
      }
      return Response.json([{ id: "italian", color: "white", example_line: repertoireName }]);
    }
    if (path === "/api/coverage/variants/italian/white") return Response.json({ dataset, variants: [] });
    if (path === "/api/coverage/old-report/identity") {
      if (heldProof) return heldProof;
      return Response.json({ id: "old-report", dataset, ...(dataset === "A" ? { verified_dataset: "A" } : {}) });
    }
    if (path === "/api/coverage/old-report/gaps") {
      if (reportUnavailable) {
        reportFailures++;
        return Response.json({ error: "Study disclosure unavailable" }, { status: 503 });
      }
      const old = report("old-report");
      return Response.json({ ...old, scan: { ...old.scan, route: null } });
    }
    if (path === "/api/coverage/b-report/gaps") return heldFirstPage ?? Response.json(report("b-report"));
    if (path === "/api/coverage/new-report/gaps") return Response.json(report("b-report"));
    if (path === "/api/coverage/b-report/gaps?offset=30") {
      gapPageReads.push(dataset);
      return Response.json({ ...report("b-report"), gaps: [gap],
        ...(foreignPage ? { dataset: "copied-profile", stale: true } : {}) });
    }
    if (path.endsWith("/studied")) return Response.json({ id: path.split("/")[3], studied: 0 });
    if (path === "/api/coverage") {
      scans.push(JSON.parse(request.body));
      return Response.json({ id: wrongScanReport ? "new-report" : "b-report" });
    }
    if (path === "/api/coverage/save") {
      mutations.push(JSON.parse(request.body));
      saveDeliveries.push(request.body);
      if (saveReceipt) return Response.json(saveReceipt);
      if (saveWithheld) return withheldPreview();
      return Response.json({ error: "Writer unavailable" }, { status: 503 });
    }
    if (path === "/api/coverage/old-report/apply") {
      const body = JSON.parse(request.body);
      mutations.push(body);
      return Response.json({ id: pending.report, command: body.command, cards: 1 });
    }
    throw new Error("Unexpected request: " + path);
  });
  try {
    await view.render();
    assert.equal(button("Scan repertoire")?.disabled, false, "the saved repertoire loads through its address");
    assert.match(document.querySelector("select").textContent, /Italian/);
    assert.equal(document.querySelector('input[placeholder]').value, "1. e4");
    assert.equal(values.get(journal + ":B"), draft);
    assert.match(document.body.textContent, /Maia/, "the saved result loads independently");
    assert.deepEqual(gapPageReads, ["B"], "restoring the selected gap uses the addressed page");
    assert.match(document.body.textContent, /The gap page does not match this Coverage report/);
    await click("Show more gaps");
    assert.equal(gapPageReads.length, 2);
    assert.equal(button("Apply to opening order for due reviews")?.disabled, false,
      "a foreign page cannot supersede the report");
    foreignPage = false;
    await click("Retry gap page");
    assert.equal(button("Show more gaps"), undefined);
    await act(async () => new Promise(resolve => setTimeout(resolve, 350)));
    assert.equal(pickerFailures, 2, "one visible retry");
    assert.equal(button("Scan repertoire")?.disabled, false);
    pickerUnavailable = false;
    repertoireName = "Updated Italian";
    await click("Retry loading repertoires");
    assert.match(document.querySelector("select").textContent, /Updated Italian/);
    assert.equal(values.get(journal + ":B"), draft);
    wrongScanReport = true;
    await click("Scan repertoire");
    assert.equal(values.get(journal + ":B"), draft, "a wrong report ID cannot overwrite the current draft");
    assert.match(document.body.textContent, /The gap page does not match this Coverage report/);
    assert.match(document.body.textContent, /Maia/, "the current report survives an invalid replacement");
    wrongScanReport = false;
    await click("Recover previous Coverage order");
    assert.equal(values.get(journal + ".apply"), predecessor, "a copied report cannot rebind the predecessor");
    assert.equal(button("Retry applying order"), undefined);
    assert.deepEqual(mutations, []);
    await click("Scan repertoire");
    assert.equal(scans[0].dataset, "B");
    assert.equal(values.get(journal + ".apply"), predecessor);

    const pagesBeforeReload = gapPageReads.length;
    let releasePage;
    heldFirstPage = new Promise(resolve => { releasePage = resolve; });
    await click("Reload gaps");
    assert.equal(button("Show more gaps")?.disabled, true, "the first-page refresh owns delivery");
    await act(async () => button("Show more gaps").click());
    assert.equal(gapPageReads.length, pagesBeforeReload, "the pending first page pauses disjoint page reads");
    await act(async () => {
      heldFirstPage = null;
      releasePage(Response.json(report("b-report")));
    });
    assert.equal(button("Show more gaps")?.disabled, false);
    assert.match(document.body.textContent, /Hidden during Study/);

    const switchDataset = next => act(async () => {
      view.setHidden(true);
      document.dispatchEvent(new window.Event("visibilitychange"));
      dataset = next;
      view.setHidden(false);
      document.dispatchEvent(new window.Event("visibilitychange"));
    });
    await switchDataset("A");
    let releaseProof;
    heldProof = new Promise(resolve => { releaseProof = resolve; });
    await click("Recover previous Coverage order");
    assert.equal(values.get(journal + ".apply"), predecessor);
    assert.equal(values.has(journal + ":A.apply"), false);
    assert.deepEqual(mutations, []);
    await act(async () => {
      releaseProof(Response.json(report("different-report")));
      heldProof = null;
    });
    assert.equal(values.get(journal + ".apply"), predecessor, "the wrong report cannot bind the predecessor");
    assert.equal(values.has(journal + ":A.apply"), false);
    assert.equal(button("Retry applying order"), undefined);
    assert.deepEqual(mutations, []);

    await click("Recover previous Coverage order");
    assert.equal(values.has(journal + ".apply"), false);
    assert.deepEqual(JSON.parse(values.get(journal + ":A.apply")), { ...pending, dataset: "A" });
    await switchDataset("B");
    assert.equal(button("Retry applying order"), undefined);
    assert.equal(button("Scan repertoire")?.disabled, false);
    assert.deepEqual(JSON.parse(values.get(journal + ":A.apply")), { ...pending, dataset: "A" });
    await switchDataset("A");
    await click("Retry applying order");
    assert.deepEqual(mutations, [{ command: pending.command, dataset: "A" }]);
    assert.equal(values.has(journal + ":A.apply"), false);
    const previousSave = { command: "old-save", draft: { report: "old-report", gap: 0, pgn: "1. e4" } };
    await act(async () => {
      values.set(journal + ".save", JSON.stringify(previousSave));
      const event = new window.Event("storage");
      Object.defineProperty(event, "key", { value: journal + ".save" });
      window.dispatchEvent(event);
    });
    await click("Recover previous Coverage save");
    await click("Retry same save");
    assert.deepEqual(mutations.at(-1), { ...previousSave, dataset: "A" });
    const parked = values.get(journal + ":A.save");
    assert.deepEqual(JSON.parse(parked), { ...previousSave, dataset: "A" });

    saveWithheld = true;
    await click("Retry same save");
    assert.equal(values.get(journal + ":A.save"), parked, "a withheld reply leaves the exact save recoverable");
    assert.match(document.body.textContent, /Saved replies are hidden during your active Study exercise/);

    // The server already accepted this exact Save, but the receipt was
    // unavailable. Reloading the original dataset cannot load the optional report.
    reportUnavailable = true;
    saveReceipt = { command: previousSave.command, lines: ["retained-line"] };
    await switchDataset("B");
    assert.equal(button("Retry same save"), undefined);
    assert.equal(values.get(journal + ":A.save"), parked);
    await switchDataset("A");
    assert.ok(reportFailures > 0, "the optional report read did not fail");
    const priorScans = scans.length;
    await click("Retry same save");
    assert.deepEqual(saveDeliveries, [parked, parked, parked]);
    assert.equal(values.has(journal + ":A.save"), false);
    assert.equal(JSON.parse(values.get(journal + ":A.saved")).command, previousSave.command);
    assert.equal(scans.length, priorScans, "the pending receipt does not authorize a scan without report inputs");

  } finally {
    await view.unmount();
  }
});

const gapPosition = {
  fen: "rnbqkbnr/pppp1ppp/8/4p3/4P3/8/PPPP1PPP/RNBQKBNR w KQkq - 0 2",
  moves: ["e2e4", "e7e5"], probability: 0.5,
};
const route = { fen: "rnbqkbnr/pppppppp/8/8/8/8/PPPPPPPP/RNBQKBNR w KQkq - 0 1", moves: [] };
const draftKey = "tempo-lean-gap-draft-v1:B";
const page = (gaps, total, disclosed = true) => ({
  id: "test-report", dataset: "B", gaps, total, model: "Maia",
  scan: { repertoire: "italian", color: "white", through: 10, route: disclosed ? route : null },
  authored: 0, unresolved: 0, ended: 0, conflict: 0,
});

function coverageRead(path) {
  switch (path) {
    case "/api/context": return Response.json({ dataset: "B" });
    case "/api/openings/repertoires?dataset=B":
      return Response.json([{ id: "italian", color: "white", example_line: "Italian" }]);
    case "/api/openings/repertoires/italian/white?dataset=B":
      return Response.json({ id: "italian", color: "white", example_line: "Italian" });
    case "/api/coverage/variants/italian/white": return Response.json({ dataset: "B", variants: [] });
    case "/api/coverage/test-report/studied": return Response.json({ id: "test-report", studied: 0 });
    default: throw new Error("Unexpected request: " + path);
  }
}

for (const { order, redact } of [
  { order: [30, 60], redact: false },
  { order: [60, 30], redact: false },
  { order: [30, 60], redact: true },
  { order: [60, 30], redact: true },
]) {
  test(`mounted Coverage settles pages ${order.join(" then ")}${redact ? " with a newer route redaction" : ""}`, async t => {
    const values = new Map([[draftKey, JSON.stringify({ book: "italian/white", report: "test-report", index: 60 })]]);
    const view = await coverageView(values);
    const firstRows = Array(30).fill(gapPosition);
    const redactedRows = Array(30).fill({ withheld: true, probability: gapPosition.probability });
    const calls = [];
    const requests = new Map();
    t.mock.method(globalThis, "fetch", async path => {
      if (path === "/api/coverage/test-report/gaps") return Response.json(page(firstRows, 61));
      if (path.startsWith("/api/coverage/test-report/gaps?offset=")) {
        const offset = Number(path.split("=").at(-1));
        calls.push(offset);
        const request = Promise.withResolvers();
        requests.set(offset, request);
        return request.promise;
      }
      return coverageRead(path);
    });
    try {
      await view.render();
      await view.click("Show more gaps");
      assert.deepEqual(calls, [60, 30], "the two addressed reads are admitted concurrently");
      for (const offset of order) {
        const response = offset === 60 ? page([gapPosition], 61) : page(redact ? redactedRows : firstRows, 61, !redact);
        await act(async () => requests.get(offset).resolve(Response.json(response)));
        if (redact && offset === 30) assert.doesNotMatch(view.document.body.textContent, /Your white reply/);
      }
      assert.match(view.document.body.textContent, /Sorting applies to the 60 loaded gaps/);
      if (redact) {
        assert.match(view.document.body.textContent, /Starting line hidden during Study/);
        assert.doesNotMatch(view.document.body.textContent, /Your white reply|1\. e4 e5/);
      } else {
        assert.match(view.document.body.textContent, /Your white reply/);
        assert.match(view.document.body.textContent, /1\. e4 e5/);
      }
      assert.deepEqual(calls, [60, 30], "neither response triggers an unrelated read");
    } finally {
      await view.unmount();
    }
  });
}

const withheldPreview = () => Response.json({
  code: "coverage_reply_withheld", error: "Saved replies are hidden during your active Study exercise.",
}, { status: 409 });
const review = (status, fields = {}) => Response.json({ report: "test-report", gap: 0, status, ...fields });
const visiblePreview = () => Response.json({
  command: "preview", new_replies: 1, responses: [], conflicts: [],
  staged: [{ position: "position", old: "Nc3", new: "Nf3", valid: true }],
});

for (const scenario of [
  "withheld review clears the cached preview",
  "withheld review cancels the active preview",
  "withheld preview clears the cached review",
  "withheld preview cancels the active review",
]) {
  test("mounted Coverage " + scenario, async t => {
    const draft = JSON.stringify({ book: "italian/white", report: "test-report", index: 0, pgn: "1. e4 e5 2. Nf3" });
    const values = new Map([[draftKey, draft]]);
    const view = await coverageView(values);
    const { document, click, button } = view;
    const incomingReview = Promise.withResolvers();
    const incomingPreview = Promise.withResolvers();
    const cached = scenario.includes("cached");
    const reviewWithheld = scenario.startsWith("withheld review");
    let reviewCalls = 0;
    let allowFreshReview = false;
    let reviewSignal;
    let previewSignal;
    t.mock.method(globalThis, "fetch", async (path, request) => {
      if (path === "/api/coverage/test-report/gaps") return Response.json(page([gapPosition], 1));
      if (path === "/api/coverage/gaps/review") {
        assert.deepEqual(JSON.parse(request.body), { report: "test-report", gap: 0 });
        reviewSignal = request.signal;
        reviewCalls++;
        if (allowFreshReview) return review("covered", { san: "Bb5" });
        if (reviewWithheld && cached && reviewCalls === 1) return review("unavailable");
        if (!reviewWithheld && cached) return review("covered", { san: "Bb5" });
        return incomingReview.promise;
      }
      if (path === "/api/coverage/preview") {
        previewSignal = request.signal;
        if (reviewWithheld && cached) return visiblePreview();
        if (!reviewWithheld) return withheldPreview();
        return incomingPreview.promise;
      }
      return coverageRead(path);
    });
    try {
      await view.render();
      await click("Review moves");
      if (reviewWithheld && cached) {
        await click("Preview");
        assert.match(document.body.textContent, /Nc3/);
        assert.equal(button("Save to repertoire")?.disabled, false);
        await click("Retry review");
      } else {
        if (!reviewWithheld && cached) assert.match(document.body.textContent, /Already covered · Bb5/);
        await click("Preview");
      }
      if (reviewWithheld) {
        await act(async () => incomingReview.resolve(review("withheld")));
        if (!cached) {
          assert.equal(previewSignal?.aborted, true, "withholding aborts this gap's active preview");
          await act(async () => incomingPreview.resolve(visiblePreview()));
        }
        assert.doesNotMatch(document.body.textContent, /Nc3|Staged repertoire changes/);
        assert.equal(button("Save to repertoire")?.disabled, true);
      } else {
        if (!cached) {
          assert.equal(reviewSignal?.aborted, true, "withholding aborts this gap's active review");
          await act(async () => incomingReview.resolve(review("covered", { san: "Bb5" })));
        }
        assert.doesNotMatch(document.body.textContent, /Already covered|Bb5/);
      }
      assert.match(document.body.textContent, /Saved replies are hidden during your active Study exercise/);
      assert.equal(button("Retry review")?.disabled, false);
      assert.equal(values.get(draftKey), draft);
      assert.equal(values.size, 1, "disclosure observations do not write to the journal");
      assert.equal(reviewCalls, reviewWithheld && cached ? 2 : 1, "invalidation never starts a review");
      allowFreshReview = true;
      await click("Retry review");
      assert.match(document.body.textContent, /Already covered · Bb5/);
      assert.doesNotMatch(document.querySelector('[aria-label="Review gap"]').textContent,
        /Saved replies are hidden during your active Study exercise/);
    } finally {
      await view.unmount();
    }
  });
}
