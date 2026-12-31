import assert from "node:assert/strict";
import { createRequire } from "node:module";
import { test } from "node:test";
import { readFile } from "node:fs/promises";
import { fileURLToPath } from "node:url";
import { build } from "esbuild";
import { parseHTML } from "linkedom";
import { act, createElement } from "react";
import { createRoot } from "react-dom/client";
import { installBoardGeometry, pressBoardKey } from "./board-fixture.js";

async function coverageView(values, { app = false, nestedEditor = false, beforeStorageWrite = () => {},
  lockRequest = async (_, options, callback) => (callback ?? options)({}) } = {}) {
  const directory = fileURLToPath(new URL(app ? "./src/" : ".", import.meta.url));
  const source = app ? await readFile(new URL("./src/main.jsx", import.meta.url), "utf8") : "";
  const entry = app ? source.slice(0, source.indexOf('\nconst root = document.getElementById("root")')) +
    "\nexport { App, Notifications };"
    : 'export { Gaps } from "./src/gaps.jsx"; export { Notifications } from "./src/notifications.jsx";' +
      (nestedEditor ? 'export { renderComparisonEditor } from "./src/edit_opening.jsx";' : "");
  const { outputFiles: [bundle] } = await build({
    stdin: { contents: entry, resolveDir: directory, loader: "jsx" },
    bundle: true, platform: "node", format: "cjs", external: ["react", "react-dom"], loader: { ".css": "empty" }, write: false,
  });
  const previous = Object.getOwnPropertyDescriptors(globalThis);
  const { document, window } = parseHTML("<html><body><main></main></body></html>");
  window.matchMedia = () => ({ matches: true });
  let hidden = false;
  Object.defineProperty(document, "hidden", { get: () => hidden });
  Object.assign(globalThis, { document, window, IS_REACT_ACT_ENVIRONMENT: true });
  const boardGlobals = {
    ...(app ? { HTMLElement: window.HTMLElement, Event: window.Event } : {}),
    requestAnimationFrame: callback => setTimeout(callback, 0),
    cancelAnimationFrame: clearTimeout,
    getComputedStyle: () => ({ getPropertyValue: () => "" }),
    ResizeObserver: class { observe() {} disconnect() {} },
  };
  Object.assign(globalThis, boardGlobals);
  const storage = contents => ({
    getItem: key => contents.get(key) ?? null,
    setItem: (key, value) => { beforeStorageWrite(key, value); contents.set(key, value); },
    removeItem: key => contents.delete(key),
  });
  Object.defineProperty(globalThis, "localStorage", { configurable: true, value: storage(values) });
  if (app) {
    const session = new Map([["tempo-opening-browser-draft:last", "B"]]);
    Object.defineProperty(globalThis, "sessionStorage", { configurable: true, value: storage(session) });
  }
  Object.defineProperty(globalThis, "navigator", { configurable: true, value: {
    locks: { request: lockRequest },
  } });
  const module = { exports: {} };
  new Function("require", "module", "exports", bundle.text)(createRequire(import.meta.url), module, module.exports);
  const { App, Gaps, Notifications, renderComparisonEditor } = module.exports;
  const renderEditor = nestedEditor ? (target, handlers) => renderComparisonEditor(target, { ...handlers, sounds: { play() {} } }) : undefined;
  const root = createRoot(document.querySelector("main"));
  const onDurableDenial = { current: null };
  const button = title => [...document.querySelectorAll("button")].find(row => row.textContent.trim() === title);
  const click = title => act(async () => {
    assert.equal(button(title)?.disabled, false, title + ": " + document.body.textContent);
    button(title).click();
  });
  return {
    document, window, button, click,
    setHidden(value) { hidden = value; },
    render: props => act(async () => root.render(createElement(Notifications, null,
      app ? createElement(App, props) : createElement(Gaps, { ...props, onDurableDenial, ...(renderEditor ? { renderEditor } : {}) })))),
    async unmount() {
      await act(async () => root.unmount());
      for (const key of ["document", "window", "localStorage", "navigator", "IS_REACT_ACT_ENVIRONMENT", ...(app ? ["sessionStorage"] : []), ...Object.keys(boardGlobals)]) {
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
  const priorScroll = window.HTMLElement.prototype.scrollIntoView;
  window.HTMLElement.prototype.scrollIntoView = () => {};
  t.after(() => { if (priorScroll) window.HTMLElement.prototype.scrollIntoView = priorScroll; else delete window.HTMLElement.prototype.scrollIntoView; });
  let dataset = "B";
  const mutations = [];
  const scans = [];
  let heldProof = null;
  let reportUnavailable = false;
  let oldReportWithheld = false;
  let boardReportWithheld = false;
  let heldScanReport;
  let heldVariantSave;
  let linkedRefreshCount = 0;
  const variantPreviewReads = [];
  const variantSaveWrites = [];
  let boardPageUnavailable = false;
  let heldBoardPage;
  let heldSelectedPage;
  let selectedPageUnavailable = false;
  let selectedBasis = "current-basis";
  let reportFailures = 0;
  let pickerUnavailable = true;
  let pickerFailures = 0;
  let repertoireName = "Italian";
  let foreignPage = true;
  let wrongScanReport = false;
  const gapPageReads = [];
  const coverageReads = [];
  let saveReceipt = null;
  const saveDeliveries = [];
  const previewReads = [];
  const gap = { fen: "rnbqkbnr/pppp1ppp/8/4p3/4P3/8/PPPP1PPP/RNBQKBNR w KQkq - 0 2",
    moves: ["e2e4", "e7e5"], probability: 0.5 };
  const selectedPageGap = { fen: "rnbqkbnr/pp1ppppp/8/2p5/4P3/8/PPPP1PPP/RNBQKBNR w KQkq - 0 2",
    moves: ["e2e4", "c7c5"], probability: 0.5 };
  const report = id => ({
    id, dataset, disclosure_basis: "current-basis", ...(dataset === "A" ? { verified_dataset: "A" } : {}),
    scan: { repertoire: "italian", color: "white", through: 10, route: {
      fen: "rnbqkbnr/pppppppp/8/8/8/8/PPPPPPPP/RNBQKBNR w KQkq - 0 1", moves: [],
    } },
    model: "Maia", total: id === "b-report" ? 31 : 0,
    gaps: id === "b-report" ? Array(30).fill(gap) : [],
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
    if (path === "/api/coverage/variants/italian/white?dataset=" + dataset) {
      return Response.json({ dataset, variants: [{ id: "linked", name: "Linked repertoire" }] });
    }
    if (path === "/api/coverage/variants/linked?dataset=" + dataset) {
      return Response.json({ dataset, replacements: [] });
    }
    if (path === "/api/coverage/variants/preview") {
      const body = JSON.parse(request.body);
      variantPreviewReads.push(body);
      return Response.json({ address: body.address, dataset, command: "linked-command-" + variantPreviewReads.length,
        draft: "linked-draft", destination: "variant", variant_name: "Linked repertoire" });
    }
    if (path === "/api/coverage/variants/save") {
      const body = JSON.parse(request.body);
      variantSaveWrites.push(body);
      if (heldVariantSave) return heldVariantSave;
      return Response.json({ address: body.draft.address, dataset, command: body.command,
        draft: "linked-draft", destination: "variant" });
    }
    if (path === "/api/coverage/old-report/gaps") {
      if (heldProof) return heldProof;
      if (reportUnavailable) {
        reportFailures++;
        return Response.json({ error: "Report unavailable" }, { status: 503 });
      }
      if (oldReportWithheld) return Response.json({
        id: "old-report", dataset, verified_dataset: dataset, withheld: true,
      });
      return Response.json(report("old-report"));
    }
    if (path === "/api/coverage/b-report/gaps") {
      coverageReads.push("first");
      if (heldBoardPage) return heldBoardPage;
      if (boardPageUnavailable) return Response.json({ error: "Coverage page temporarily unavailable" }, { status: 503 });
      return Response.json(boardReportWithheld ? { id: "b-report", dataset, withheld: true } : report("b-report"));
    }
    if (path === "/api/coverage/new-report/gaps") return Response.json(report("b-report"));
    if (path === "/api/coverage/b-linked/gaps" || /^\/api\/coverage\/b-linked-fresh-\d+\/gaps$/.test(path)) {
      const result = report(path.split("/")[3]);
      return Response.json({ ...result, total: 1, gaps: [gap], variant_name: "Linked repertoire",
        scan: { ...result.scan, variant: "linked" } });
    }
    if (/^\/api\/coverage\/b-linked-fresh-\d+\/gap\?dataset=B&ordinal=0$/.test(path)) return Response.json({
      id: path.split("/")[3], dataset, ordinal: 0, disclosure_basis: "current-basis", status: "ready",
    });
    if (path === "/api/coverage/b-scanned/gaps") return heldScanReport;
    if (path === "/api/coverage/b-report/gaps?offset=30") {
      gapPageReads.push(dataset);
      coverageReads.push("selected");
      if (heldSelectedPage) return heldSelectedPage;
      if (selectedPageUnavailable) return Response.json({ error: "Additional gaps temporarily unavailable" }, { status: 503 });
      return Response.json({ ...report("b-report"), disclosure_basis: selectedBasis, gaps: [selectedPageGap],
        ...(foreignPage ? { dataset: "copied-profile", stale: true } : {}) });
    }
    if (path.endsWith("/studied")) return Response.json({ id: path.split("/")[3], studied: 0 });
    if (path === "/api/coverage") {
      scans.push(JSON.parse(request.body));
      return Response.json({ id: heldScanReport ? "b-scanned" : wrongScanReport ? "new-report" : scans.at(-1).variant ? `b-linked-fresh-${++linkedRefreshCount}` : "b-report" });
    }
    if (path === "/api/coverage/preview") {
      previewReads.push(JSON.parse(request.body));
      return Response.json({ error: "Fixture preview unavailable" }, { status: 400 });
    }
    if (path === "/api/coverage/save") {
      mutations.push(JSON.parse(request.body));
      saveDeliveries.push(request.body);
      if (saveReceipt) return Response.json(saveReceipt);
      return Response.json({ error: "Writer unavailable" }, { status: 503 });
    }
    if (path === "/api/coverage/old-report/apply") {
      const body = JSON.parse(request.body);
      mutations.push(body);
      return Response.json({ id: pending.report, command: body.command, cards: 1 });
    }
    throw new Error("Unexpected request: " + path);
  });
  const lichess = () => [...document.querySelectorAll("a")].find(link => link.textContent.trim() === "Analyze on Lichess");
  const visible = visible => act(async () => {
    view.setHidden(!visible);
    document.dispatchEvent(new window.Event("visibilitychange"));
  });
  try {
    await view.render();
    assert.equal(button("Scan repertoire")?.disabled, false, "the saved repertoire loads through its address");
    assert.match(document.querySelector("select").textContent, /Italian/);
    assert.equal(document.querySelector('input[placeholder]').value, "1. e4");
    assert.equal(values.get(journal + ":B"), draft);
    assert.deepEqual(gapPageReads, ["B"], "restoring the selected gap uses the addressed page");
    assert.match(document.body.textContent, /The gap page does not match this Coverage report/);
    assert.doesNotMatch(document.body.textContent, /31 gaps to cover/,
      "a failed selected-page authorization conceals the first page too");
    assert.equal(Boolean(lichess()), false);
    await act(async () => new Promise(resolve => setTimeout(resolve, 350)));
    assert.equal(pickerFailures, 2, "one visible retry");
    assert.equal(button("Scan repertoire")?.disabled, false);
    pickerUnavailable = false;
    repertoireName = "Updated Italian";
    await click("Retry loading repertoires");
    assert.match(document.querySelector("select").textContent, /Updated Italian/);
    foreignPage = false;
    await click("Reload gaps");
    assert.deepEqual(coverageReads.slice(-2), ["first", "selected"]);
    assert.equal(gapPageReads.length, 2);
    assert.match(document.body.textContent, /Maia/, "the saved report returns after both pages authorize");
    assert.equal(button("Apply to opening order for due reviews")?.disabled, false);
    assert.equal(values.get(journal + ":B"), draft);
    assert.ok(lichess(), "the previously authorized later gap has a Lichess link");

    const draftWithPgn = JSON.stringify({ ...JSON.parse(draft), pgn: "1. e4 c5 2. c3" });
    const publishDraft = data => act(async () => {
      values.set(journal + ":B", data);
      const event = new window.Event("storage");
      Object.defineProperty(event, "key", { value: journal + ":B" });
      window.dispatchEvent(event);
    });
    await publishDraft(draftWithPgn);
    assert.equal(document.querySelector("textarea")?.value || document.querySelector("textarea")?.defaultValue || document.querySelector("textarea")?.textContent, "1. e4 c5 2. c3");

    const peer = new BroadcastChannel("tempo-opening-disclosure");
    const observed = new BroadcastChannel("tempo-opening-disclosure");
    try {
      const recheck = Promise.withResolvers();
      heldBoardPage = recheck.promise;
      await act(async () => {
        const hint = new Promise(resolve => { observed.onmessage = resolve; });
        peer.postMessage(null);
        await hint;
      });
      assert.ok(!lichess(), "a peer issuance retires export before the refreshed disclosure basis arrives");
      assert.ok(!document.querySelector("textarea"), "withhold the selected draft while checking");
      assert.equal(values.get(journal + ":B"), draftWithPgn);
      await act(async () => {
        heldBoardPage = null;
        recheck.resolve(Response.json({ id: "b-report", dataset, withheld: true }));
      });
      assert.ok(!lichess());
      await click("Reload gaps");
      assert.ok(lichess(), "independently authorized page restores export");
    } finally { peer.close(); observed.close(); }

    let releaseBoardPage;
    heldBoardPage = new Promise(resolve => { releaseBoardPage = resolve; });
    await act(async () => {
      view.setHidden(true);
      document.dispatchEvent(new window.Event("visibilitychange"));
      view.setHidden(false);
      document.dispatchEvent(new window.Event("visibilitychange"));
    });
    assert.doesNotMatch(document.body.textContent, /31 gaps to cover/, "the old report is concealed while its return read is held");
    assert.equal(Boolean(lichess()), false, "the old gap cannot export while refreshing");
    assert.equal(values.get(journal + ":B"), draftWithPgn);
    await act(async () => {
      heldBoardPage = null;
      boardPageUnavailable = true;
      releaseBoardPage(Response.json({ error: "Coverage page temporarily unavailable" }, { status: 503 }));
    });
    await act(async () => new Promise(resolve => setTimeout(resolve, 350)));
    assert.match(document.body.textContent, /Coverage page temporarily unavailable/);
    assert.equal(Boolean(lichess()), false, "a failed refresh cannot restore the protected gap");
    assert.equal(values.get(journal + ":B"), draftWithPgn);

    await visible(false);
    boardPageUnavailable = false;
    let releaseSelectedPage;
    heldSelectedPage = new Promise(resolve => { releaseSelectedPage = resolve; });
    const readCount = gapPageReads.length;
    await visible(true);
    assert.match(document.body.textContent, /31 gaps to cover/, "the fresh first page is allowed");
    assert.equal(gapPageReads.length, readCount + 1, "the selected gap still requires its addressed later page");
    assert.equal(Boolean(lichess()), false, "the first page cannot authorize a selected gap from a later page");
    assert.equal(document.querySelector("textarea"), null);
    await act(async () => {
      heldSelectedPage = null;
      releaseSelectedPage(Response.json({ id: "b-report", dataset, withheld: true }));
    });
    assert.match(document.body.textContent, /Finish the active Study exercise before viewing these coverage gaps/);
    assert.equal(Boolean(lichess()), false);
    assert.equal(values.get(journal + ":B"), draftWithPgn);
    await click("Reload gaps");
    assert.ok(lichess(), "a subsequent authorized page restores the selected gap");
    await click("Preview");
    assert.equal(previewReads.at(-1)?.pgn, "1. e4 c5 2. c3", "the resumed report uses the exact unsaved PGN");
    assert.equal(values.get(journal + ":B"), draftWithPgn);

    selectedPageUnavailable = true;
    await click("Show more gaps");
    await act(async () => new Promise(resolve => setTimeout(resolve, 350)));
    assert.match(document.body.textContent, /Additional gaps temporarily unavailable/);
    assert.doesNotMatch(document.body.textContent, /31 gaps to cover/,
      "an append failure conceals the previously authorized report");
    assert.equal(Boolean(lichess()), false, "an append failure removes the independent selected gap export");
    assert.equal(values.get(journal + ":B"), draftWithPgn);
    selectedPageUnavailable = false;
    await click("Reload gaps");
    assert.deepEqual(coverageReads.slice(-2), ["first", "selected"]);
    assert.ok(lichess());

    const variantAcceptedKey = "tempo-lean-variant-save-v1:B.accepted";
    const variantReceipt = JSON.stringify({ dataset: "B", command: "accepted-variant" });
    boardPageUnavailable = true;
    await act(async () => {
      values.set(variantAcceptedKey, variantReceipt);
      const event = new window.Event("storage");
      Object.defineProperty(event, "key", { value: variantAcceptedKey });
      window.dispatchEvent(event);
    });
    await act(async () => new Promise(resolve => setTimeout(resolve, 350)));
    assert.match(document.body.textContent, /Coverage page temporarily unavailable/);
    assert.doesNotMatch(document.body.textContent, /31 gaps to cover/,
      "a same-view first-page refresh failure conceals the report");
    assert.equal(Boolean(lichess()), false, "a same-view refresh failure removes the selected gap export");
    assert.equal(values.get(variantAcceptedKey), variantReceipt);
    assert.equal(values.get(journal + ":B"), draftWithPgn);
    boardPageUnavailable = false;
    await click("Reload gaps");
    assert.deepEqual(coverageReads.slice(-2), ["first", "selected"]);
    assert.ok(lichess());

    const firstGapDraft = JSON.stringify({ ...JSON.parse(draftWithPgn), index: 0 });
    await publishDraft(firstGapDraft);
    const selectedRequests = gapPageReads.length;
    let releaseCanceledPage;
    heldSelectedPage = new Promise(resolve => { releaseCanceledPage = resolve; });
    await publishDraft(draftWithPgn);
    assert.equal(gapPageReads.length, selectedRequests + 1);
    await publishDraft(firstGapDraft);
    await act(async () => {
      heldSelectedPage = null;
      releaseCanceledPage(Response.json({ error: "Canceled later page failed" }, { status: 400 }));
    });
    assert.ok(lichess(), "a stale later-page failure leaves the currently authorized first gap available");
    assert.doesNotMatch(document.body.textContent, /Canceled later page failed/);
    assert.equal(values.get(journal + ":B"), firstGapDraft);

    await publishDraft(draft);
    selectedBasis = "advanced-basis";
    await click("Show more gaps");
    assert.match(document.body.textContent, /Coverage changed while loading gaps/);
    assert.doesNotMatch(document.body.textContent, /31 gaps to cover/, "an append from a different basis clears the previous pages");
    assert.equal(Boolean(lichess()), false, "a previously authorized later gap cannot export after the basis changes");
    assert.equal(values.get(journal + ":B"), draft);
    selectedBasis = "current-basis";
    await click("Reload gaps");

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

    oldReportWithheld = true;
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

    // The server already accepted this exact Save, but its first reply was
    // lost. Reloading the original dataset cannot load the optional report.
    reportUnavailable = true;
    saveReceipt = { command: previousSave.command, lines: ["retained-line"] };
    await switchDataset("B");
    assert.equal(button("Retry same save"), undefined);
    assert.equal(values.get(journal + ":A.save"), parked);
    await switchDataset("A");
    assert.ok(reportFailures > 0, "the optional report read did not fail");
    const priorScans = scans.length;
    await click("Retry same save");
    assert.deepEqual(saveDeliveries, [parked, parked]);
    assert.equal(values.has(journal + ":A.save"), false);
    assert.equal(JSON.parse(values.get(journal + ":A.saved")).command, previousSave.command);
    assert.equal(scans.length, priorScans, "the pending receipt does not authorize a scan without report inputs");

    await switchDataset("B");
    values.set(journal + ":B", JSON.stringify({ through: 8 }));
    const route = { fen: report("b-report").scan.route.fen, moves: ["e2e4", "c7c5", "g1f3", "b8c6", "c2c3"] };
    const renderBoardStart = (dataset, key = dataset) => view.render({
      key: "board-start-" + key,
      start: { dataset, book: { id: "italian", color: "white" }, route },
    });
    await renderBoardStart("A");
    assert.equal(button("Scan from board position"), undefined, "another profile cannot open this position");
    await renderBoardStart("B");
    assert.equal(button("Scan repertoire"), undefined, "the addressed board form owns the primary action");
    assert.equal(scans.length, priorScans, "opening the form makes no scan request");
    const fromOtherTab = JSON.stringify({ through: 8, pgn: "1. e4 e5" });
    values.set(journal + ":B", fromOtherTab);
    await click("Scan from board position");
    assert.equal(scans.length, priorScans, "a fresh draft written before click prevents delivery");
    assert.equal(values.get(journal + ":B"), fromOtherTab);
    assert.match(document.body.textContent, /Save or clear the current gap draft/);
    values.set(journal + ":B", JSON.stringify({ through: 8 }));
    await click("Scan from board position");
    assert.deepEqual(scans.at(-1), { dataset: "B", repertoire: "italian", color: "white", route, through: 8 });
    assert.match(document.body.textContent, /31 gaps to cover/);
    const draftAfterScan = values.get(journal + ":B");
    boardReportWithheld = true;
    await switchDataset("B");
    assert.doesNotMatch(document.body.textContent, /31 gaps to cover/);
    assert.match(document.body.textContent, /Finish the active Study exercise before viewing these coverage gaps/);
    assert.equal(values.get(journal + ":B"), draftAfterScan, "concealing an old report keeps its command journal");

    const linkedDraft = JSON.stringify({ book: "italian/white", through: 8, variant: "linked",
      variantDataset: "B", report: "b-linked", index: 0 });
    values.set(journal + ":B", linkedDraft);
    await renderBoardStart("B", "linked");
    assert.match(document.body.textContent, /Continue this PGN/);
    const variantText = () => document.querySelector("textarea");
    const enterVariant = pgn => {
      variantText().value = pgn;
      variantText().dispatchEvent(new window.Event("input", { bubbles: true }));
    };
    const startedScans = scans.length;
    const firstVariantInput = "1. e4 e5 2. Nc3";
    await act(async () => {
      enterVariant(firstVariantInput);
      button("Scan from board position").click();
    });
    assert.equal(scans.length, startedScans, "fresh linked-variant text blocks dispatch even before the button rerenders");
    assert.equal(button("Scan from board position").disabled, true);
    assert.equal(values.get(journal + ":B"), linkedDraft);

    await act(async () => enterVariant(""));
    let releaseScanReport;
    heldScanReport = new Promise(resolve => { releaseScanReport = resolve; });
    await click("Scan from board position");
    assert.equal(scans.length, startedScans + 1);
    const secondVariantInput = "1. e4 e5 2. Nf3";
    await act(async () => enterVariant(secondVariantInput));
    await act(async () => {
      releaseScanReport(Response.json({ ...report("b-scanned"), model: "New board report" }));
      heldScanReport = null;
    });
    assert.match(document.body.textContent, /The gap draft changed during the scan/);
    assert.doesNotMatch(document.body.textContent, /New board report/);
    assert.equal(values.get(journal + ":B"), linkedDraft);
    await click("Preview");
    assert.equal(variantPreviewReads.at(-1)?.pgn, secondVariantInput, "the exact newer text is still editable");

    const otherReceipt = JSON.stringify({ dataset: "B", command: "other-variant",
      address: { kind: "override", base: "italian", variant: "linked", color: "white", ply: 4 } });
    const linkedAcceptedKey = "tempo-lean-variant-save-v1:B.accepted";
    await act(async () => {
      values.set(linkedAcceptedKey, otherReceipt);
      const event = new window.Event("storage");
      Object.defineProperty(event, "key", { value: linkedAcceptedKey });
      window.dispatchEvent(event);
    });
    assert.equal(button("Scan from board position").disabled, true, "an unrelated receipt cannot clear the gap draft");
    await click("Preview");
    assert.equal(variantPreviewReads.at(-1)?.pgn, secondVariantInput);

    let releaseVariantSave;
    heldVariantSave = new Promise(resolve => { releaseVariantSave = resolve; });
    await click("Save to Linked repertoire");
    const submitted = variantSaveWrites.at(-1);
    assert.equal(submitted.draft.pgn, secondVariantInput);
    const thirdVariantInput = "1. e4 e5 2. d4";
    await act(async () => enterVariant(thirdVariantInput));
    await act(async () => {
      releaseVariantSave(Response.json({ address: submitted.draft.address, dataset, command: submitted.command,
        draft: "linked-draft", destination: "variant" }));
      heldVariantSave = null;
    });
    assert.equal(JSON.parse(values.get(linkedAcceptedKey)).command, submitted.command);
    await settleAnalysis();
    assert.equal(button("Scan from board position").disabled, true, "the exact receipt for an older draft cannot clear newer text");
    assert.equal(document.querySelector(".retained-gap-draft")?.textContent, thirdVariantInput);
    assert.equal(variantSaveWrites.at(-1)?.draft.pgn, secondVariantInput, "the closed gap cannot publish the newer text automatically");
    await click("Discard draft and continue");
    assert.equal(button("Scan from board position").disabled, false, "explicit resolution permits the accepted save to continue");

    assert.equal(JSON.parse(values.get(journal + ":B")).report, "b-linked-fresh-1", "the completed old scan adopts its refreshed report");
    const fourthVariantInput = "1. e4 e5 2. c3";
    await act(async () => enterVariant(fourthVariantInput));
    await click("Preview");
    let releaseHiddenVariantSave;
    heldVariantSave = new Promise(resolve => { releaseHiddenVariantSave = resolve; });
    await click("Save to Linked repertoire");
    const hiddenSave = variantSaveWrites.at(-1);
    assert.equal(hiddenSave.draft.pgn, fourthVariantInput);
    await visible(false);
    await act(async () => {
      releaseHiddenVariantSave(Response.json({ address: hiddenSave.draft.address, dataset, command: hiddenSave.command,
        draft: "linked-draft", destination: "variant" }));
      heldVariantSave = null;
    });
    assert.equal(JSON.parse(values.get(linkedAcceptedKey)).command, hiddenSave.command);
    await visible(true);
    assert.equal(button("Scan from board position").disabled, false,
      "an exact receipt accepted while hidden clears only the unchanged saved text on return");

    assert.equal(JSON.parse(values.get(journal + ":B")).report, "b-linked-fresh-2", "the hidden accepted save advances after return");
    const retainedLinkedDraft = values.get(journal + ":B");
    const retainedVariantInput = "1. e4 e5 2. Bb5";
    await act(async () => enterVariant(retainedVariantInput));
    assert.equal(button("Scan from board position").disabled, true);
    boardReportWithheld = false;
    await publishDraft(JSON.stringify({ book: "italian/white", report: "b-report", index: 0, through: 8 }));
    const otherReportScans = scans.length;
    await click("Scan from board position");
    assert.equal(scans.length, otherReportScans + 1, "another report's scan stays independent of the retained variant text");
    await publishDraft(retainedLinkedDraft);
    assert.equal(button("Scan from board position").disabled, true);
    await click("Preview");
    assert.equal(variantPreviewReads.at(-1)?.pgn, retainedVariantInput, "the other report cannot clear the original draft");

    await view.render({ key: "override-draft" });
    await click("Edit variant");
    const overrideForm = () => [...document.querySelectorAll("fieldset")]
      .find(node => node.querySelector("legend")?.textContent === "Add a replacement move");
    const overrideText = () => overrideForm().querySelector("textarea");
    const overrideValue = () => overrideText().value || overrideText().defaultValue;
    const overridePly = () => overrideForm().querySelector("select");
    async function typeOverride(pgn, ply) {
      await act(async () => {
        overrideText().value = pgn;
        overrideText().dispatchEvent(new window.Event("input", { bubbles: true }));
      });
      await act(async () => {
        overridePly().querySelector(`option[value="${ply}"]`).selected = true;
        overridePly().dispatchEvent(new window.Event("change", { bubbles: true }));
      });
    }
    async function clickOverride(label) {
      await act(async () => {
        const control = [...overrideForm().querySelectorAll("button")].find(node => node.textContent === label);
        assert.ok(control && !control.disabled, label);
        control.click();
      });
    }
    const draftOverride = "1. e4 e5 2. c3";
    await typeOverride(draftOverride, "2");
    await clickOverride("Preview");
    assert.deepEqual(variantPreviewReads.at(-1), { dataset: "B", pgn: draftOverride,
      address: { kind: "override", base: "italian", color: "white", variant: "linked", ply: 2 } });

    await act(async () => {
      const prior = JSON.parse(values.get(linkedAcceptedKey));
      values.set(linkedAcceptedKey, JSON.stringify({ ...prior, command: "peer-independent-save",
        address: { kind: "gap", report: "unrelated", gap: 7 } }));
      const event = new window.Event("storage");
      Object.defineProperty(event, "key", { value: linkedAcceptedKey });
      window.dispatchEvent(event);
    });
    assert.equal(overrideValue(), draftOverride, "a peer receipt retires only the override preview");
    assert.equal(overridePly().value, "2");
    assert.doesNotMatch(overrideForm().textContent, /Save to Linked repertoire/);
    await visible(false);
    assert.equal(overrideForm(), undefined, "hidden context conceals the editor");
    await visible(true);
    await click("Edit variant");
    assert.equal(overrideValue(), draftOverride, "the addressed draft survives hide and reauthorization");
    assert.equal(overridePly().value, "2");
    assert.equal(button("Scan repertoire").disabled, false, "override inputs do not block a Coverage scan");

    await clickOverride("Preview");
    heldVariantSave = new Promise(resolve => { releaseVariantSave = resolve; });
    await clickOverride("Save to Linked repertoire");
    const savedOverride = variantSaveWrites.at(-1);
    const newerOverride = "1. d4 d5 2. c4";
    await typeOverride(newerOverride, "0");
    await act(async () => {
      releaseVariantSave(Response.json({ address: savedOverride.draft.address, dataset, command: savedOverride.command,
        draft: "linked-draft", destination: "variant" }));
      heldVariantSave = null;
    });
    assert.equal(overrideValue(), newerOverride, "a matching receipt cannot clear newer Override PGN");
    assert.equal(overridePly().value, "0", "a matching receipt cannot clear a newer authored ply");

    await clickOverride("Preview");
    let releaseHiddenOverride;
    heldVariantSave = new Promise(resolve => { releaseHiddenOverride = resolve; });
    await clickOverride("Save to Linked repertoire");
    const hiddenOverride = variantSaveWrites.at(-1);
    assert.equal(hiddenOverride.draft.pgn, newerOverride);
    assert.equal(hiddenOverride.draft.address.ply, 0);
    await visible(false);
    await act(async () => {
      releaseHiddenOverride(Response.json({ address: hiddenOverride.draft.address, dataset, command: hiddenOverride.command,
        draft: "linked-draft", destination: "variant" }));
      heldVariantSave = null;
    });
    assert.equal(JSON.parse(values.get(linkedAcceptedKey)).command, hiddenOverride.command);
    await visible(true);
    await click("Edit variant");
    assert.equal(overrideValue(), "", "an exact receipt clears the unchanged Override PGN accepted while hidden");
    assert.equal(overridePly().value, "");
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
  id: "test-report", dataset: "B", disclosure_basis: "test-basis", gaps, total, model: "Maia",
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
    case "/api/coverage/variants/italian/white?dataset=B": return Response.json({ dataset: "B", variants: [] });
    case "/api/coverage/test-report/studied": return Response.json({ id: "test-report", studied: 0 });
    default: throw new Error("Unexpected request: " + path);
  }
}

const withheldPreview = () => Response.json({
  code: "opening_answer_withheld", error: "Finish the active Study exercise before reviewing these moves.",
}, { status: 409 });
const review = (status, fields = {}) => Response.json(status === "covered" ? {
  status: "ranked", moves: [{ first_move: "f1b5", distance: 0 }], coverage: { kind: "saved", first_move: "f1b5" },
} : status === "ranked" ? { status, moves: fields.choices ?? [], coverage: { kind: "gap" }, nearby_distance: 3 } : { status });
const settleAnalysis = () => act(async () => new Promise(resolve => setTimeout(resolve, 160)));
const visiblePreview = () => Response.json({
  command: "preview", new_replies: 1, responses: [], conflicts: [],
  staged: [{ position: "position", old: "Nc3", new: "Nf3", valid: true }],
});

test("mounted Coverage requests its threat independently of pending and failed automatic review", async t => {
  const values = new Map([[draftKey, JSON.stringify({ book: "italian/white", report: "test-report", index: 0 })]]);
  const view = await coverageView(values);
  const { document, window, click } = view;
  t.after(installBoardGeometry(window));
  const previousScroll = window.HTMLElement.prototype.scrollIntoView;
  window.HTMLElement.prototype.scrollIntoView = () => {};
  t.after(() => {
    if (previousScroll) window.HTMLElement.prototype.scrollIntoView = previousScroll;
    else delete window.HTMLElement.prototype.scrollIntoView;
  });
  const ordinary = Promise.withResolvers();
  const reviews = [];
  const threats = [];
  t.mock.method(globalThis, "fetch", async (path, request) => {
    if (path === "/api/coverage/test-report/gaps") return Response.json(page([gapPosition], 1));
    if (path === "/api/openings/similar-moves") {
      reviews.push(JSON.parse(request.body));
      return ordinary.promise;
    }
    if (path === "/api/analysis/threat") {
      threats.push(JSON.parse(request.body));
      return Response.json({ status: "unavailable" });
    }
    return coverageRead(path);
  });
  const waitForDebounce = () => act(() => new Promise(resolve => setTimeout(resolve, 150)));
  try {
    await view.render();
    await click("Work on next gap");
    await settleAnalysis();
    assert.equal(reviews.length, 1);
    assert.equal(reviews[0].fen, gapPosition.fen);
    const board = document.querySelector('[aria-label="Review gap"] .board-display');
    assert.equal(board.dataset.fen, gapPosition.fen);
    await act(async () => pressBoardKey(window, board, "x"));
    assert.equal(document.querySelector("[data-threat-toggle]").getAttribute("aria-pressed"), "true");
    await waitForDebounce();
    assert.deepEqual(threats, [{ fen: gapPosition.fen }], "the pending gap review cannot block the explicit threat request");
    assert.match(document.body.textContent, /Checking Similar moves/);
    assert.match(document.body.textContent, /Threat analysis is unavailable/);
    await act(async () => ordinary.resolve(review("unavailable")));
    await waitForDebounce();
    assert.deepEqual(threats, [{ fen: gapPosition.fen }], "review failure does not restart the threat");
    assert.match(document.body.textContent, /Similar moves is unavailable/);
    assert.match(document.body.textContent, /Threat analysis is unavailable/);
  } finally {
    await view.unmount();
  }
});

test("a scanned gap can hand its exact arrival off for marking while reply analysis is unavailable", async t => {
  const draft = JSON.stringify({ book: "italian/white", report: "test-report", index: 0, pgn: "1. e4 e5 2. Nf3" });
  const values = new Map([[draftKey, draft]]);
  const view = await coverageView(values);
  const handoffs = [];
  t.mock.method(globalThis, "fetch", async path => {
    if (path === "/api/coverage/test-report/gaps") return Response.json(page([gapPosition], 1));
    if (path === "/api/openings/similar-moves") return review("unavailable");
    return coverageRead(path);
  });
  try {
    await view.render({ onOutside: start => handoffs.push(start) });
    await settleAnalysis();
    assert.match(view.document.body.textContent, /Similar moves is unavailable/);
    await view.click("Review marking e5 outside repertoire");
    assert.deepEqual(handoffs, [{ dataset: "B", outside: {
      color: "white", target: "italian", name: "Italian", movement: "e7e5", route: { fen: route.fen, moves: ["e2e4"] },
    } }]);
    assert.equal(values.get(draftKey), draft);
  } finally {
    await view.unmount();
  }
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
      if (path === "/api/openings/similar-moves") {
        assert.equal(JSON.parse(request.body).fen, gapPosition.fen);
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
      await settleAnalysis();
      if (reviewWithheld && cached) {
        await click("Preview");
        assert.match(document.body.textContent, /Nc3/);
        assert.equal(button("Save to repertoire")?.disabled, false);
        await click("Retry Similar moves");
        await settleAnalysis();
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
        assert.equal(button("Save to repertoire"), undefined);
      } else {
        if (!cached) {
          assert.equal(reviewSignal?.aborted, true, "withholding aborts this gap's active review");
          await act(async () => incomingReview.resolve(review("covered", { san: "Bb5" })));
        }
        assert.doesNotMatch(document.body.textContent, /Already covered|Bb5/);
      }
      assert.match(document.body.textContent, /Finish the active Study exercise before (?:reviewing these moves|viewing these coverage gaps)/);
      assert.equal(button("Reload gaps")?.disabled, false);
      assert.equal(document.querySelector('[aria-label="Review gap"]'), null);
      assert.equal(values.get(draftKey), draft);
      assert.equal(values.size, 1, "disclosure observations do not write to the journal");
      assert.equal(reviewCalls, reviewWithheld && cached ? 2 : 1, "invalidation never starts a review");
      allowFreshReview = true;
      await click("Reload gaps");
      await settleAnalysis();
      assert.match(document.body.textContent, /Already covered · Bb5/);
      assert.doesNotMatch(document.querySelector('[aria-label="Review gap"]').textContent,
        /Finish the active Study exercise before (?:reviewing these moves|viewing these coverage gaps)/);
    } finally {
      await view.unmount();
    }
  });
}

const variantAccept = (window, values) => act(async () => {
  const key = "tempo-lean-variant-save-v1:B.accepted";
  values.set(key, JSON.stringify({ dataset: "B", command: "accepted-variant" }));
  const event = new window.Event("storage");
  Object.defineProperty(event, "key", { value: key });
  window.dispatchEvent(event);
});

for (const nextBasis of ["test-basis", "changed-basis"]) {
  test("mounted Coverage refreshes the same report on " + nextBasis, async t => {
    const draft = JSON.stringify({ book: "italian/white", report: "test-report", index: 0, pgn: "1. e4 e5 2. Nf3" });
    const values = new Map([[draftKey, draft]]);
    const view = await coverageView(values);
    const { document, window, click } = view;
    let reportReads = 0;
    let reviewReads = 0;
    t.mock.method(globalThis, "fetch", async path => {
      if (path === "/api/coverage/test-report/gaps") {
        return Response.json({ ...page([gapPosition], 1), disclosure_basis: reportReads++ ? nextBasis : "test-basis" });
      }
      if (path === "/api/openings/similar-moves") {
        reviewReads++;
        return review("covered", { san: "Bb5" });
      }
      if (path === "/api/coverage/preview") return visiblePreview();
      return coverageRead(path);
    });
    try {
      await view.render();
      await settleAnalysis();
      await click("Preview");
      assert.match(document.body.textContent, /Already covered · Bb5/);
      assert.match(document.body.textContent, /Nc3/);
      await variantAccept(window, values);
      assert.equal(reportReads, 2);
      assert.equal(reviewReads, 1, "a page read does not synchronously start another analysis request");
      assert.match(document.body.textContent, /Your white reply/, "the freshly authorized gap remains editable");
      if (nextBasis === "changed-basis") {
        assert.doesNotMatch(document.body.textContent, /Already covered|Bb5|Nc3/);
      } else {
        assert.match(document.body.textContent, /Already covered · Bb5/);
        assert.match(document.body.textContent, /Nc3/);
      }
      assert.equal(values.get(draftKey), draft);
    } finally {
      await view.unmount();
    }
  });
}

for (const allowed of [false, true]) {
  test("mounted Coverage reauthorizes a closest position before displaying it when " + (allowed ? "allowed" : "withheld"), async t => {
    const values = new Map([[draftKey, JSON.stringify({ book: "italian/white", report: "test-report", index: 0 })]]);
    const view = await coverageView(values);
    const { document, click, button } = view;
    const refresh = Promise.withResolvers();
    const move = { first_move: "g1f3", san: "Nf3", score: { kind: "centipawns", white: 10 } };
    const ranked = () => review("ranked", { choices: [{ ...move, distance: 2 }] });
    const nearby = () => Response.json({ status: "ranked", coverage: { kind: "gap" }, nearby: [{
      ...move, distance: 2, target: { card: "saved-example", version: "v1" }, example: { fen: route.fen, position_id: "other" },
    }] });
    let reviewReads = 0;
    t.mock.method(globalThis, "fetch", async (path, request) => {
      if (path === "/api/coverage/test-report/gaps") return Response.json(page([gapPosition], 1));
      if (path === "/api/openings/similar-moves") { reviewReads++; return JSON.parse(request.body).nearby ? refresh.promise : ranked(); }
      if (path === "/api/openings/repertoires?dataset=B&learner_color=white") return coverageRead("/api/openings/repertoires?dataset=B");
      return coverageRead(path);
    });
    try {
      await view.render();
      await settleAnalysis();
      await click("Similar positions");
      await settleAnalysis();
      assert.equal(reviewReads, 2, "opening comparison asks the owner for current nearby evidence");
      assert.equal(button("Nf3 · Distance 2"), undefined, "the example waits for the current response");
      await act(async () => refresh.resolve(allowed ? nearby() : review("withheld")));
      if (allowed) {
        await click("Nf3 · Distance 2");
        assert.ok(document.querySelector('[aria-label="Compare positions"]'));
      } else {
        assert.equal(button("Nf3 · Distance 2"), undefined);
        assert.match(document.body.textContent, /hidden during your active Study exercise/);
      }
    } finally {
      await view.unmount();
    }
  });
}

for (const discoverViaAppend of [false, true]) {
  test("mounted Coverage conceals a scan after withholding from " + (discoverViaAppend ? "an append" : "the same report"), async t => {
    const draft = JSON.stringify({ book: "italian/white", report: "test-report", index: 0, pgn: "1. e4 e5 2. Nf3" });
    const clean = JSON.stringify({ ...JSON.parse(draft), pgn: "" });
    const values = new Map([[draftKey, clean]]);
    const view = await coverageView(values);
    const { document, window, click } = view;
    const scanPage = Promise.withResolvers();
    const withheld = () => Response.json({
      dataset: "B", id: "test-report", withheld: true, disclosure_basis: "changed-basis",
    });
    let reads = 0;
    let scanSignal;
    t.mock.method(globalThis, "fetch", async (path, request) => {
      if (path === "/api/coverage/test-report/gaps") {
        if (!reads++) return Response.json(page(Array(30).fill(gapPosition), 31));
        scanSignal = request.signal;
        return scanPage.promise;
      }
      if (path === "/api/coverage") return Response.json({ id: "test-report" });
      if (path === "/api/coverage/test-report/gaps?offset=30") return withheld();
      return coverageRead(path);
    });
    try {
      await view.render();
      assert.match(document.body.textContent, /Your white reply/);
      await click("Scan repertoire");
      assert.equal(reads, 2);
      await act(async () => {
        values.set(draftKey, draft);
        const event = new window.Event("storage");
        Object.defineProperty(event, "key", { value: draftKey });
        window.dispatchEvent(event);
      });
      if (discoverViaAppend) {
        await click("Show more gaps");
        assert.doesNotMatch(document.body.textContent, /Your white reply|1\. e4 e5/);
        assert.equal(scanSignal?.aborted, true, "known withholding fences the delayed scan page");
        await act(async () => scanPage.resolve(Response.json(page(Array(30).fill(gapPosition), 31))));
      } else {
        await act(async () => scanPage.resolve(withheld()));
      }
      assert.doesNotMatch(document.body.textContent, /Your white reply|1\. e4 e5/);
      assert.match(document.body.textContent, /Finish the active Study exercise before viewing these coverage gaps/);
      assert.equal(values.get(draftKey), draft);
    } finally {
      await view.unmount();
    }
  });
}

for (const order of [null, "denial first", "reload first"]) {
  test("mounted Coverage keeps the exact Save recoverable after withholding" + (order ? " with " + order : ""), async t => {
    const draft = JSON.stringify({ book: "italian/white", report: "test-report", index: 0, pgn: "1. e4 e5 2. Nf3" });
    const values = new Map([[draftKey, draft]]);
    const view = await coverageView(values);
    const { document, click } = view;
    const saves = [];
    const heldReload = Promise.withResolvers();
    const heldRetry = Promise.withResolvers();
    let reportReads = 0;
    const lichess = () => document.querySelector('a[href*="lichess.org"]');
    t.mock.method(globalThis, "fetch", async (path, request) => {
      if (path === "/api/coverage/test-report/gaps") {
        return reportReads++ === 1 && order ? heldReload.promise : Response.json(page([gapPosition], 1));
      }
      if (path === "/api/openings/similar-moves") return review("covered", { san: "Bb5" });
      if (path === "/api/coverage/preview") return visiblePreview();
      if (path === "/api/coverage/save") {
        saves.push(request.body);
        if (saves.length === 1) return withheldPreview();
        if (saves.length === 2 && order) return heldRetry.promise;
        return Response.json({ command: "preview", lines: ["accepted-line"] });
      }
      if (path === "/api/coverage") return Response.json({ id: "test-report" });
      return coverageRead(path);
    });
    try {
      await view.render();
      await settleAnalysis();
      await click("Preview");
      assert.match(document.body.textContent, /Already covered · Bb5/);
      await click("Save to repertoire");
      assert.doesNotMatch(document.body.textContent, /Already covered|Bb5|Nc3/);
      assert.equal(values.get(draftKey + ".save"), saves[0]);
      assert.equal(values.get(draftKey), draft);
      if (order) {
        await click("Reload gaps");
        await click("Retry same save");
        if (order === "denial first") {
          await act(async () => heldRetry.resolve(withheldPreview()));
          await act(async () => heldReload.resolve(Response.json(page([gapPosition], 1))));
        } else {
          await act(async () => heldReload.resolve(Response.json(page([gapPosition], 1))));
          assert.ok(lichess());
          await act(async () => heldRetry.resolve(withheldPreview()));
        }
        assert.equal(Boolean(lichess()), false, "the denied exact command retires the overlapping reload");
        assert.equal(values.get(draftKey + ".save"), saves[0]);
        assert.equal(values.get(draftKey), draft);
      }
      await click("Retry same save");
      // The accepted command's digest can finish after its HTTP response under load.
      for (let i = 0; i < 100 && values.has(draftKey + ".save"); i++) {
        await act(async () => new Promise(resolve => setTimeout(resolve, 20)));
      }
      assert.deepEqual(saves, Array(order ? 3 : 2).fill(saves[0]));
      assert.equal(values.has(draftKey + ".save"), false);
      assert.equal(JSON.parse(values.get(draftKey + ".saved")).command, "preview");
    } finally {
      await view.unmount();
    }
  });
}

test("mounted Coverage drops a variant gap preview when the report basis changes", async t => {
  const draft = JSON.stringify({
    book: "italian/white", report: "test-report", index: 0, variant: "linked", variantDataset: "B",
  });
  const values = new Map([[draftKey, draft]]);
  const view = await coverageView(values);
  const { document, window, click, button } = view;
  let reportReads = 0;
  const previews = [];
  t.mock.method(globalThis, "fetch", async (path, request) => {
    if (path === "/api/coverage/test-report/gaps") {
      const result = page([gapPosition], 1);
      return Response.json({
        ...result, scan: { ...result.scan, variant: "linked" }, variant_name: "Linked repertoire",
        disclosure_basis: reportReads++ ? "changed-basis" : "test-basis",
      });
    }
    if (path === "/api/coverage/variants/italian/white?dataset=B") {
      return Response.json({ dataset: "B", variants: [{ id: "linked", name: "Linked repertoire" }] });
    }
    if (path === "/api/coverage/variants/preview") {
      const body = JSON.parse(request.body);
      previews.push(body.pgn);
      return Response.json({ address: body.address, dataset: body.dataset, command: "linked-preview",
        draft: "linked-draft", destination: "variant", variant_name: "Linked repertoire", moves: ["Nc3", "Nf3"] });
    }
    return coverageRead(path);
  });
  try {
    await view.render();
    const edited = "1. e4 e5 2. Nf3";
    await act(async () => {
      const input = document.querySelector("textarea");
      input.value = edited;
      input.dispatchEvent(new window.Event("input", { bubbles: true }));
    });
    await click("Preview");
    assert.match(document.body.textContent, /Nc3/);
    assert.ok(button("Save to Linked repertoire"));
    await variantAccept(window, values);
    assert.equal(reportReads, 2);
    assert.doesNotMatch(document.body.textContent, /Nc3/);
    assert.equal(button("Save to Linked repertoire"), undefined);
    await click("Preview");
    assert.deepEqual(previews, [edited, edited], "the mounted draft stays with its address");
    assert.equal(values.get(draftKey), draft);
  } finally {
    await view.unmount();
  }
});

for (const crossesLeadIn of [true, false]) {
  test("mounted Coverage reauthorizes " + (crossesLeadIn ? "a protected" : "a safe") + " lead after withheld review", async t => {
    const draft = JSON.stringify({ book: "italian/white", report: "test-report", index: 0, pgn: "1. e4 e5 2. Nf3" });
    const values = new Map([[draftKey, draft]]);
    const view = await coverageView(values);
    const { document, button, click } = view;
    const reauthorize = Promise.withResolvers();
    const links = () => document.querySelectorAll('a.lichess-analysis-link');
    const gapReads = [];
    t.mock.method(globalThis, "fetch", async (path, request) => {
      if (path === "/api/coverage/test-report/gaps") {
        gapReads.push(path);
        if (gapReads.length === 2) return reauthorize.promise;
        return Response.json(page([gapPosition], 1));
      }
      if (path === "/api/openings/similar-moves") {
        assert.equal(JSON.parse(request.body).fen, gapPosition.fen);
        return review("withheld");
      }
      return coverageRead(path);
    });
    try {
      await view.render();
      assert.match(document.body.textContent, /1\. e4 e5/);
      assert.equal(links().length, 1);
      await settleAnalysis();
      assert.doesNotMatch(document.body.textContent, /1\. e4 e5|Forecast gaps/);
      assert.equal(links().length, 0);
      assert.equal(document.querySelector("textarea"), null);
      assert.equal(gapReads.length, 1);
      await click("Reload gaps");
      assert.equal(gapReads.length, 2);
      assert.equal(links().length, 0, "the link stays concealed until its addressed page resolves");
      await act(async () => reauthorize.resolve(Response.json(crossesLeadIn ? {
        id: "test-report", dataset: "B", withheld: true, disclosure_basis: "active-study",
      } : { ...page([gapPosition], 1), disclosure_basis: "active-study" })));
      if (crossesLeadIn) {
        assert.match(document.body.textContent, /before viewing these coverage gaps/);
        assert.doesNotMatch(document.body.textContent, /1\. e4 e5/);
        assert.equal(links().length, 0);
        await click("Reload gaps");
      } else {
        assert.ok(document.querySelector('[aria-label="Review gap"]'), "the safe page may open the shared workspace");
      }
      assert.match(document.body.textContent, /1\. e4 e5/);
      assert.equal(links().length, 1);
      assert.equal(values.get(draftKey), draft);
    } finally {
      await view.unmount();
    }
  });
}

for (const scanWithheld of [true, false]) for (const phase of ["POST", "page"]) {
  test("mounted Coverage honors " + (scanWithheld ? "withheld scan" : "a changed scan basis") + ` after another tab changes the draft during ${phase}`, async t => {
    const draft = { book: "italian/white", report: "test-report", index: 0, pgn: "" };
    const values = new Map([[draftKey, JSON.stringify(draft)]]);
    const view = await coverageView(values);
    const { document, window, click } = view;
    const scanPage = Promise.withResolvers();
    const scanPost = Promise.withResolvers();
    let reads = 0;
    let scanSignal;
    t.mock.method(globalThis, "fetch", async (path, request) => {
      if (path === "/api/coverage/test-report/gaps") {
        if (!reads++) return Response.json(page([gapPosition], 1));
        scanSignal = request.signal;
        return scanPage.promise;
      }
      if (path === "/api/coverage") return phase === "POST" ? scanPost.promise : Response.json({ id: "test-report" });
      return coverageRead(path);
    });
    try {
      await view.render();
      await click("Scan repertoire");
      assert.equal(reads, phase === "POST" ? 1 : 2);
      const edited = JSON.stringify({ ...draft, pgn: "1. e4 e5 2. Bc4" });
      await act(async () => {
        values.set(draftKey, edited);
        const event = new window.Event("storage");
        Object.defineProperty(event, "key", { value: draftKey });
        window.dispatchEvent(event);
      });
      if (phase === "POST") await act(async () => scanPost.resolve(Response.json({ id: "test-report" })));
      assert.equal(reads, 2, "the scan result must still be observed for disclosure");
      assert.equal(scanSignal.aborted, false, "changing PGN keeps the report address current");
      assert.match(document.body.textContent, /Your white reply/);
      await act(async () => scanPage.resolve(Response.json(scanWithheld ? {
        id: "test-report", dataset: "B", withheld: true, disclosure_basis: "active-study",
      } : { ...page([], 0), disclosure_basis: "active-study" })));
      assert.match(document.body.textContent, scanWithheld ? /before viewing these coverage gaps/ : /Coverage changed while loading gaps/);
      assert.doesNotMatch(document.body.textContent, /Your white reply|1\. e4 e5/);
      assert.equal(document.querySelector('a[href*="lichess.org"]'), null);
      assert.equal(values.get(draftKey), edited);
    } finally {
      scanPost.resolve(Response.json({ id: "test-report" }));
      scanPage.resolve(Response.json(page([], 0)));
      await view.unmount();
    }
  });
}

test("mounted Coverage honors withheld scan after the addressed variant draft changes", async t => {
  const draft = JSON.stringify({
    book: "italian/white", report: "test-report", index: 0, variant: "linked", variantDataset: "B",
  });
  const values = new Map([[draftKey, draft]]);
  const view = await coverageView(values);
  const { document, window, click } = view;
  const scanPage = Promise.withResolvers();
  const variantPage = () => {
    const result = page([gapPosition], 1);
    return Response.json({ ...result, scan: { ...result.scan, variant: "linked" }, variant_name: "Linked repertoire" });
  };
  let reads = 0;
  let previewPgn;
  t.mock.method(globalThis, "fetch", async (path, request) => {
    if (path === "/api/coverage/test-report/gaps") return reads++ === 1 ? scanPage.promise : variantPage();
    if (path === "/api/coverage/variants/italian/white?dataset=B") {
      return Response.json({ dataset: "B", variants: [{ id: "linked", name: "Linked repertoire" }] });
    }
    if (path === "/api/coverage") return Response.json({ id: "test-report" });
    if (path === "/api/coverage/variants/preview") {
      const body = JSON.parse(request.body);
      previewPgn = body.pgn;
      return Response.json({ address: body.address, dataset: "B", command: "linked-preview",
        draft: "linked-draft", destination: "variant", variant_name: "Linked repertoire" });
    }
    return coverageRead(path);
  });
  try {
    await view.render();
    await click("Scan repertoire");
    assert.equal(reads, 2);
    const edited = "1. e4 e5 2. Bc4";
    await act(async () => {
      const input = document.querySelector("textarea");
      input.value = edited;
      input.dispatchEvent(new window.Event("input", { bubbles: true }));
    });
    await act(async () => scanPage.resolve(Response.json({
      id: "test-report", dataset: "B", withheld: true, disclosure_basis: "active-study",
    })));
    assert.match(document.body.textContent, /before viewing these coverage gaps/);
    assert.doesNotMatch(document.body.textContent, /Your white reply|1\. e4 e5/);
    assert.equal(document.querySelector('a[href*="lichess.org"]'), null);
    await click("Reload gaps");
    await click("Preview");
    assert.equal(previewPgn, edited);
    assert.equal(values.get(draftKey), draft);
  } finally {
    await view.unmount();
  }
});

for (const action of ["gap preview", "override compare", "gap save", "another variant's comparison"]) {
  test("mounted Coverage checks report scope on withheld " + action, async t => {
    const compares = action.includes("compar");
    const related = action !== "another variant's comparison";
    const reportVariant = related ? "linked" : "other-variant";
    const draft = JSON.stringify({
      book: "italian/white", report: "test-report", index: 0, variant: "linked", variantDataset: "B",
    });
    const values = new Map([[draftKey, draft]]);
    const view = await coverageView(values);
    const { document, window, click, button } = view;
    const links = () => document.querySelectorAll('a.lichess-analysis-link');
    const override = () => [...document.querySelectorAll("fieldset")]
      .find(form => form.querySelector("legend")?.textContent === "Add a replacement move");
    const previewBodies = [];
    const saveBodies = [];
    let reads = 0;
    let studyActive = false;
    let comparisons = 0;
    t.mock.method(globalThis, "fetch", async (path, request) => {
      if (path === "/api/coverage/test-report/gaps") {
        reads++;
        if (studyActive) return Response.json({
          id: "test-report", dataset: "B", withheld: true, disclosure_basis: "blind-study",
        });
        const result = page([gapPosition], 1);
        return Response.json({ ...result, scan: { ...result.scan, variant: reportVariant }, variant_name: "Linked repertoire" });
      }
      if (path === "/api/coverage/variants/italian/white?dataset=B") {
        return Response.json({ dataset: "B", variants: [{ id: "linked", name: "Linked repertoire" }] });
      }
      if (path === "/api/coverage/variants/linked?dataset=B") {
        return Response.json({ dataset: "B", replacements: [], withheld: false });
      }
      if (path === "/api/coverage/variants/preview") {
        const body = JSON.parse(request.body);
        previewBodies.push(body);
        if (studyActive && action === "gap preview") return withheldPreview();
        return Response.json({ address: body.address, dataset: body.dataset, command: "linked-preview",
          draft: "linked-draft", destination: "variant", variant_name: "Linked repertoire",
          comparison: body.address.kind === "override" });
      }
      if (path === "/api/coverage/variants/compare") {
        comparisons++;
        const body = JSON.parse(request.body);
        assert.deepEqual(body.draft.address, { kind: "override", base: "italian", color: "white", variant: "linked", ply: 2 });
        return withheldPreview();
      }
      if (path === "/api/coverage/variants/save") {
        saveBodies.push(request.body);
        if (saveBodies.length === 1) return withheldPreview();
        const body = JSON.parse(request.body);
        return Response.json({ address: body.draft.address, dataset: body.dataset, command: body.command,
          draft: "linked-draft", destination: "variant" });
      }
      return coverageRead(path);
    });
    try {
      await view.render();
      assert.match(document.body.textContent, /1\. e4 e5/);
      assert.equal(links().length, 1);
      if (compares) await click("Edit variant");
      const edited = "1. e4 e5 2. Nf3";
      await act(async () => {
        const textarea = (compares ? override() : document).querySelector("textarea");
        textarea.value = edited;
        textarea.dispatchEvent(new window.Event("input", { bubbles: true }));
      });
      if (compares) {
        await act(async () => {
          const select = override().querySelector("select");
          select.querySelector('option[value="2"]').selected = true;
          select.dispatchEvent(new window.Event("change", { bubbles: true }));
        });
        await act(async () => [...override().querySelectorAll("button")]
          .find(control => control.textContent === "Preview").click());
        await click("Compare with Stockfish");
        assert.equal(comparisons, 1);
      } else if (action === "gap save") {
        await click("Preview");
        await click("Save to Linked repertoire");
      } else {
        studyActive = true;
        await click("Preview");
      }
      assert.match(document.body.textContent, /Finish the active Study exercise/);
      assert.equal(reads, 1, "withholding never reads the report on its own");
      assert.equal(values.get(draftKey), draft);
      if (!related) {
        assert.equal(links().length, 1);
        assert.equal(button("Reload gaps"), undefined);
        return;
      }
      assert.equal(links().length, 0, "the prior authorized report link is concealed");
      assert.doesNotMatch(document.body.textContent, /Your white reply|1 gap to cover/);
      assert.equal(button("Reload gaps")?.disabled, false);
      if (action === "gap save") {
        const pendingKey = "tempo-lean-variant-save-v1:B";
        const pending = JSON.parse(values.get(pendingKey));
        assert.deepEqual(JSON.parse(saveBodies[0]), {
          draft: pending.draft, command: pending.command, dataset: pending.expected.dataset,
        });
        assert.equal(pending.draft.pgn, edited);
        studyActive = true;
        await click("Retry same variant save");
        for (let i = 0; i < 100 && values.has(pendingKey); i++) await act(async () => new Promise(resolve => setTimeout(resolve, 20)));
        assert.deepEqual(saveBodies, [saveBodies[0], saveBodies[0]]);
        assert.equal(values.has(pendingKey), false);
        assert.equal(JSON.parse(values.get(pendingKey + ".accepted")).command, pending.command);
        assert.equal(links().length, 0, "receipt recovery does not disclose the report");
      } else {
        studyActive = false;
        await click("Reload gaps");
        assert.equal(reads, 2);
        assert.equal(links().length, 1);
        if (!compares) {
          await click("Preview");
          assert.deepEqual(previewBodies.map(body => body.pgn), [edited, edited]);
        }
      }
    } finally {
      await view.unmount();
    }
  });
}

for (const trigger of ["gap preview", "override compare", "changed scan basis", "replacement listing", "removal preview", "removal save"]) {
  test("mounted Coverage retires same-variant sibling evidence after " + trigger, async t => {
    const draft = JSON.stringify({
      book: "italian/white", report: "test-report", index: 0, variant: "linked", variantDataset: "B",
    });
    const values = new Map([[draftKey, draft]]);
    const view = await coverageView(values);
    const { document, window, click, button } = view;
    const form = legend => [...document.querySelectorAll("fieldset")]
      .find(node => node.querySelector("legend")?.textContent === legend);
    const override = () => form("Add a replacement move");
    const edit = (node, pgn) => act(async () => {
      const textarea = node.querySelector("textarea");
      textarea.value = pgn;
      textarea.dispatchEvent(new window.Event("input", { bubbles: true }));
    });
    const clickInside = (node, label) => act(async () => {
      const control = [...node.querySelectorAll("button")].find(candidate => candidate.textContent.trim() === label);
      assert.equal(control?.disabled, false);
      control.click();
    });
    const deniedListing = Promise.withResolvers();
    const replacement = { position: "replacement-position", movement: "Bc4", alternate: "f1c4",
      route: { ...route, moves: ["e2e4", "e7e5", "f1c4"] }, ply: 2 };
    let changed = false;
    let listingReads = 0;
    const saves = [];
    const safePage = () => {
      const result = page([gapPosition], 1);
      return Response.json({ ...result, scan: { ...result.scan, variant: "linked" }, variant_name: "Linked repertoire",
        disclosure_basis: changed ? "new-basis" : "test-basis" });
    };
    const list = (replacements, withheld) => Response.json({ dataset: "B", replacements, withheld });
    t.mock.method(globalThis, "fetch", async (path, request) => {
      if (path === "/api/coverage/test-report/gaps") return safePage();
      if (path === "/api/coverage") return Response.json({ id: "test-report" });
      if (path === "/api/coverage/variants/italian/white?dataset=B") {
        return Response.json({ dataset: "B", variants: [{ id: "linked", name: "Linked repertoire" }] });
      }
      if (path === "/api/coverage/variants/linked?dataset=B") {
        listingReads++;
        if (trigger === "replacement listing") return deniedListing.promise;
        if (changed) return list([], trigger !== "changed scan basis");
        return list([replacement], false);
      }
      if (path === "/api/coverage/variants/preview") {
        const body = JSON.parse(request.body);
        if (changed && (body.address.kind === "gap" || body.address.kind === "remove")) return withheldPreview();
        return Response.json({ address: body.address, dataset: "B", command: body.address.kind + "-command",
          draft: body.address.kind + "-draft", destination: "variant", variant_name: "Linked repertoire",
          comparison: body.address.kind === "override", removes: body.address.kind === "remove" ? 1 : null,
          moves: body.address.kind === "override" ? ["Nc3", "Nf3"] : null });
      }
      if (path === "/api/coverage/variants/compare") {
        if (changed) return withheldPreview();
        return Response.json({
          command: "override-command", dataset: "B", notation: { g1f3: "Nf3" },
          evaluation: { status: "evaluated", lines: [{ first_move: "g1f3", score: { kind: "centipawns", white: 20 },
            variation: ["Nf3", "Nc6"] }] },
        });
      }
      if (path === "/api/coverage/variants/save") {
        saves.push(request.body);
        if (saves.length === 1) return withheldPreview();
        const body = JSON.parse(request.body);
        return Response.json({ address: body.draft.address, dataset: "B", command: body.command,
          draft: "remove-draft", destination: "variant" });
      }
      return coverageRead(path);
    });
    try {
      await view.render();
      await click("Edit variant");
      const overridePgn = "1. e4 e5 2. Nf3";
      await edit(override(), overridePgn);
      await act(async () => {
        const select = override().querySelector("select");
        select.querySelector('option[value="2"]').selected = true;
        select.dispatchEvent(new window.Event("change", { bubbles: true }));
      });
      await clickInside(override(), "Preview");
      await click("Compare with Stockfish");
      assert.match(override().textContent, /Italian plays Nc3/);
      assert.match(override().textContent, /Nf3 Nc6/);
      assert.match(document.body.textContent, /Your white reply/);
      if (trigger !== "replacement listing") {
        assert.match(form("Saved replacement moves").textContent, /e4 e5 Bc4/);
        if (trigger !== "removal preview") {
          await click("Review removal");
          assert.ok(button("Confirm removal"));
        }
      }
      changed = true;
      if (trigger === "gap preview") {
        await edit(form("Fill this gap"), "1. e4 e5 2. d4");
        await clickInside(form("Fill this gap"), "Preview");
      } else if (trigger === "override compare") {
        await click("Compare with Stockfish");
      } else if (trigger === "changed scan basis") {
        await click("Scan repertoire");
      } else if (trigger === "replacement listing") {
        await act(async () => deniedListing.resolve(list([{ position: "other", movement: "d4", alternate: "d2d4" }], true)));
      } else if (trigger === "removal preview") {
        await click("Review removal");
      } else {
        await click("Confirm removal");
      }
      assert.doesNotMatch(override().textContent, /Italian plays Nc3|Nf3 Nc6/);
      assert.equal(override().querySelector("textarea").value || override().querySelector("textarea").defaultValue,
        overridePgn, "cached evidence is discarded while the exact override draft survives");
      assert.doesNotMatch(form("Saved replacement moves").textContent, /e4 e5 Bc4|Remove Bc4/);
      assert.equal(button("Confirm removal"), undefined);
      if (trigger === "replacement listing") {
        assert.equal(listingReads, 1, "the withholding listing keeps its newly authorized rows without rereading");
        assert.match(form("Saved replacement moves").textContent, /d4/);
      }
      if (trigger === "changed scan basis") {
        assert.match(document.body.textContent, /1 gap to cover/);
      } else {
        assert.equal(document.querySelector('a[href*="lichess.org"]'), null);
        assert.equal(values.get(draftKey), draft);
      }
      if (trigger === "removal save") {
        const pendingKey = "tempo-lean-variant-save-v1:B";
        const pending = JSON.parse(values.get(pendingKey));
        assert.equal(pending.draft.address.kind, "remove");
        assert.equal(pending.draft.address.variant, "linked");
        await click("Retry same variant save");
        assert.deepEqual(saves, [saves[0], saves[0]]);
        assert.equal(values.has(pendingKey), false);
        assert.equal(JSON.parse(values.get(pendingKey + ".accepted")).command, pending.command);
      }
    } finally {
      await view.unmount();
    }
  });
}

for (const read of ["retained reload", "first matching page", "first unrelated page"]) {
  test("mounted Coverage fences a " + read + " during a variant denial", async t => {
    const draft = JSON.stringify({
      book: "italian/white", report: "test-report", index: 0, variant: "linked", variantDataset: "B",
    });
    const values = new Map([[draftKey, draft]]);
    const view = await coverageView(values);
    const { document, window, click } = view;
    const retained = read === "retained reload";
    const variant = read === "first unrelated page" ? "other-variant" : "linked";
    const held = Promise.withResolvers();
    let reportReads = 0;
    const authorizedPage = () => {
      const result = page([gapPosition], 1);
      return Response.json({ ...result, scan: { ...result.scan, variant } });
    };
    const links = () => document.querySelectorAll('a.lichess-analysis-link');
    t.mock.method(globalThis, "fetch", async (path, request) => {
      if (path === "/api/coverage/test-report/gaps") {
        const readNumber = ++reportReads;
        return readNumber === (retained ? 2 : 1) ? held.promise : authorizedPage();
      }
      if (path === "/api/coverage/variants/italian/white?dataset=B") {
        return Response.json({ dataset: "B", variants: [{ id: "linked", name: "Linked repertoire" }] });
      }
      if (path === "/api/coverage/variants/linked?dataset=B") {
        return Response.json({ dataset: "B", replacements: [{
          position: "replacement-position", movement: "Bc4", alternate: "f1c4",
          route: { ...route, moves: ["e2e4", "e7e5", "f1c4"] }, ply: 2,
        }] });
      }
      if (path === "/api/coverage/variants/preview") {
        const body = JSON.parse(request.body);
        if (body.address.kind === "remove") return withheldPreview();
        assert.equal(body.address.kind, "override");
        return Response.json({ address: body.address, dataset: "B", command: "override-command",
          draft: "override-draft", destination: "variant", comparison: true });
      }
      if (path === "/api/coverage/variants/compare") return withheldPreview();
      return coverageRead(path);
    });
    try {
      await view.render();
      await click("Edit variant");
      if (retained) {
        assert.equal(links().length, 1);
        await click("Review removal");
        assert.equal(links().length, 0);
        await click("Reload gaps");
      }
      assert.equal(reportReads, retained ? 2 : 1);
      const override = [...document.querySelectorAll("fieldset")]
        .find(form => form.querySelector("legend")?.textContent === "Add a replacement move");
      await act(async () => {
        const textarea = override.querySelector("textarea");
        textarea.value = "1. e4 e5 2. Nf3";
        textarea.dispatchEvent(new window.Event("input", { bubbles: true }));
      });
      await act(async () => {
        const select = override.querySelector("select");
        select.querySelector('option[value="2"]').selected = true;
        select.dispatchEvent(new window.Event("change", { bubbles: true }));
      });
      await act(async () => [...override.querySelectorAll("button")]
        .find(control => control.textContent.trim() === "Preview").click());
      await click("Compare with Stockfish");
      assert.equal(links().length, 0);
      await act(async () => held.resolve(authorizedPage()));
      if (variant === "linked") {
        assert.equal(links().length, 0, "an earlier allowed page cannot undo the matching denial");
        assert.match(document.body.textContent, /Finish the active Study exercise/);
        await click("Reload gaps");
      }
      assert.equal(links().length, 1, "a fresh or unrelated authorized page may publish");
      assert.equal(values.get(draftKey), draft);
    } finally {
      await view.unmount();
    }
  });
}

for (const { kind, withheld, originVerified } of [
  { kind: "save", withheld: true, originVerified: true },
  { kind: "save", withheld: false, originVerified: true },
  { kind: "apply", withheld: true, originVerified: true },
  { kind: "apply", withheld: false, originVerified: true },
  { kind: "apply", withheld: true, originVerified: false },
]) {
  test("mounted Coverage applies " + (withheld ? "withholding" : "a changed basis") +
    " during predecessor " + kind + " recovery" + (originVerified ? "" : " with an unverified origin"), async t => {
    const draft = JSON.stringify({ book: "italian/white", report: "test-report", index: 0, pgn: "1. e4 e5 2. Nf3" });
    const key = "tempo-lean-gap-draft-v1." + kind;
    const command = kind === "save"
      ? { draft: { report: "test-report", gap: 0, pgn: "1. e4 e5 2. Nf3" }, command: "old-save" }
      : { report: "test-report", command: "old-order" };
    const values = new Map([[draftKey, draft], [key, JSON.stringify(command)]]);
    const view = await coverageView(values);
    let reads = 0;
    t.mock.method(globalThis, "fetch", async path => {
      if (path === "/api/coverage/test-report/gaps") {
        if (!reads++) return Response.json(page([gapPosition], 1));
        return Response.json(withheld
          ? { id: "test-report", dataset: "B", verified_dataset: originVerified ? "B" : null, withheld: true, disclosure_basis: "protected" }
          : { ...page([], 0), verified_dataset: "B", disclosure_basis: "protected" });
      }
      return coverageRead(path);
    });
    try {
      await view.render();
      assert.ok(view.document.querySelector('a[href*="lichess.org"]'));
      await view.click("Recover previous Coverage " + (kind === "apply" ? "order" : "save"));
      assert.equal(Boolean(view.document.querySelector('a[href*="lichess.org"]')), false,
        "the recovery observation retires the previously visible export");
      if (originVerified) {
        assert.deepEqual(JSON.parse(values.get(draftKey + "." + kind)), { ...command, dataset: "B" });
        assert.equal(values.has(key), false);
      } else {
        assert.equal(values.has(draftKey + "." + kind), false);
        assert.equal(values.get(key), JSON.stringify(command));
      }
      assert.equal(values.get(draftKey), draft);
    } finally {
      await view.unmount();
    }
  });
}

for (const { kind, outcome } of [
  { kind: "save", outcome: "changed" },
  { kind: "apply", outcome: "changed" },
  { kind: "save", outcome: "withheld" },
  { kind: "apply", outcome: "withheld" },
  { kind: "apply", outcome: "continued pagination" },
  { kind: "apply", outcome: "unrelated report" },
]) {
  test(`mounted Coverage keeps first-page authorization coherent during predecessor ${kind} recovery (${outcome})`, async t => {
    const report = outcome === "unrelated report" ? "another-report" : "test-report";
    const pgn = "1. e4 e5 2. Nf3";
    const index = outcome === "continued pagination" ? 30 : 0;
    const draft = JSON.stringify({ book: "italian/white", report: "test-report", index, pgn });
    const key = "tempo-lean-gap-draft-v1." + kind;
    const command = kind === "save"
      ? { draft: { report, gap: index, pgn }, command: "previous-save" }
      : { report, command: "previous-order" };
    const values = new Map([[draftKey, draft], [key, JSON.stringify(command)]]);
    const view = await coverageView(values);
    const older = Promise.withResolvers();
    const first = index === 30 ? page(Array(30).fill(gapPosition), 31) : page([gapPosition], 1);
    const latest = { ...(index === 30 ? first : page([], 0)), disclosure_basis: "new-basis", verified_dataset: "B" };
    const withheld = report => ({ id: report, dataset: "B", ...(report === "test-report" ? { verified_dataset: "B" } : {}),
      withheld: true, disclosure_basis: "new-basis" });
    let firstReads = 0;
    let offsetReads = 0;
    let firstSignal;
    t.mock.method(globalThis, "fetch", async (path, request) => {
      if (path === "/api/coverage/test-report/gaps") {
        if (!firstReads++) {
          firstSignal = request.signal;
          return older.promise;
        }
        return Response.json(outcome === "withheld" ? withheld(report) : latest);
      }
      if (path === "/api/coverage/another-report/gaps") return Response.json(withheld(report));
      if (path === "/api/coverage/test-report/gaps?offset=30") {
        offsetReads++;
        return Response.json({ ...page([gapPosition], 31), disclosure_basis: "new-basis" });
      }
      return coverageRead(path);
    });
    try {
      await view.render();
      await view.click("Recover previous Coverage " + (kind === "save" ? "save" : "order"));
      if (report === "test-report") {
        assert.deepEqual(JSON.parse(values.get(draftKey + "." + kind)), { ...command, dataset: "B" });
        assert.equal(values.has(key), false);
      } else {
        assert.equal(values.get(key), JSON.stringify(command));
        assert.equal(values.has(draftKey + "." + kind), false);
      }
      await act(async () => older.resolve(Response.json(first)));
      if (index === 30) {
        assert.equal(offsetReads, 1, "the recovered first-page basis passed to the retained pagination read");
        assert.doesNotMatch(view.document.body.textContent, /Coverage changed while loading gaps/);
      }
      const links = view.document.querySelectorAll('a.lichess-analysis-link');
      assert.equal(links.length, index === 30 || outcome === "unrelated report" ? 1 : 0);
      if (outcome !== "unrelated report" && outcome !== "withheld") assert.equal(firstSignal.aborted, true);
      assert.equal(values.get(draftKey), draft);
    } finally {
      await view.unmount();
    }
  });
}

for (const { variant, schedule } of [
  { variant: true, schedule: "first page" },
  { variant: false, schedule: "return to profile" },
  { variant: true, schedule: "return to profile" },
  { variant: false, schedule: "switch profile" },
]) {
  test(`mounted Coverage routes exact ${variant ? "variant" : "base"} Save withholding on ${schedule}`, async t => {
    const report = "test-report";
    const pgn = "1. e4 e5 2. Nf3";
    const address = { kind: "gap", report, gap: 0 };
    const baseCommand = { draft: { report, gap: 0, pgn }, command: "save-command", dataset: "B" };
    const variantCommand = { draft: { address, pgn }, command: "save-command",
      expected: { address, dataset: "B", command: "save-command", draft: "save-draft", destination: "variant" } };
    const pendingKey = variant ? "tempo-lean-variant-save-v1:B" : draftKey + ".save";
    const savedDraft = { book: "italian/white", report, index: 0, pgn,
      ...(variant ? { variant: "linked", variantDataset: "B" } : {}) };
    const pending = JSON.stringify(variant ? variantCommand : baseCommand);
    const values = new Map([[draftKey, JSON.stringify(savedDraft)], [pendingKey, pending]]);
    if (schedule === "switch profile") values.set("tempo-lean-gap-draft-v1:A", JSON.stringify(savedDraft));
    const view = await coverageView(values);
    const first = Promise.withResolvers();
    const save = Promise.withResolvers();
    let activeDataset = "B";
    let reads = 0;
    let attempts = 0;
    const reportPage = () => {
      const result = { ...page([gapPosition], 1), dataset: activeDataset };
      return variant ? { ...result, scan: { ...result.scan, variant: "linked" } } : result;
    };
    t.mock.method(globalThis, "fetch", async path => {
      if (path === "/api/context") return Response.json({ dataset: activeDataset });
      if (path === "/api/coverage/test-report/gaps") {
        reads++;
        return schedule === "first page" ? first.promise : Response.json(reportPage());
      }
      if (path === (variant ? "/api/coverage/variants/save" : "/api/coverage/save")) {
        attempts++;
        return save.promise;
      }
      if (path === "/api/coverage/variants/italian/white?dataset=B") {
        return Response.json({ dataset: "B", variants: [{ id: "linked", name: "Linked repertoire" }] });
      }
      if (path === "/api/coverage/variants/italian/white?dataset=A") {
        return Response.json({ dataset: "A", variants: [] });
      }
      if (path === "/api/openings/repertoires?dataset=A") {
        return Response.json([{ id: "italian", color: "white", example_line: "Italian in A" }]);
      }
      return coverageRead(path);
    });
    try {
      await view.render();
      await view.click(variant ? "Retry same variant save" : "Retry same save");
      assert.equal(attempts, 1);
      if (schedule !== "first page") {
        for (const hidden of [true, false]) {
          await act(async () => {
            if (hidden && schedule === "switch profile") activeDataset = "A";
            view.setHidden(hidden);
            view.document.dispatchEvent(new view.window.Event("visibilitychange"));
          });
        }
        assert.equal(reads, 2);
        assert.ok(view.document.querySelector('a[href*="lichess.org"]'));
      }
      await act(async () => save.resolve(withheldPreview()));
      if (schedule === "first page") await act(async () => first.resolve(Response.json(reportPage())));
      assert.equal(Boolean(view.document.querySelector('a[href*="lichess.org"]')), schedule === "switch profile");
      assert.equal(values.get(pendingKey), pending);
    } finally {
      await view.unmount();
    }
  });
}

for (const { variant, destination } of [
  { variant: false, destination: "same report" },
  { variant: true, destination: "same report" },
  { variant: true, destination: "another report" },
  { variant: false, destination: "another profile" },
]) {
  test(`mounted Openings routes a denied ${variant ? "variant" : "base"} Coverage Save across Browse to ${destination}`, async t => {
    const report = "test-report";
    const pgn = "1. e4 e5 2. Nf3";
    const address = { kind: "gap", report, gap: 0 };
    const baseCommand = { draft: { report, gap: 0, pgn }, command: "save-command", dataset: "B" };
    const variantCommand = { draft: { address, pgn }, command: "save-command",
      expected: { address, dataset: "B", command: "save-command", draft: "save-draft", destination: "variant" } };
    const pendingKey = variant ? "tempo-lean-variant-save-v1:B" : draftKey + ".save";
    const draft = { book: "italian/white", report, index: 0, pgn,
      ...(variant ? { variant: "linked", variantDataset: "B" } : {}) };
    const pending = JSON.stringify(variant ? variantCommand : baseCommand);
    const values = new Map([[draftKey, JSON.stringify(draft)], [pendingKey, pending]]);
    const view = await coverageView(values, { app: true });
    const save = Promise.withResolvers();
    const reads = [];
    const attempts = [];
    let activeDataset = "B";
    t.mock.method(globalThis, "fetch", async (path, request) => {
      if (path === "/api/context") return Response.json({ dataset: activeDataset });
      if (path === "/api/openings/browse") return Response.json({ kind: "page", disclosure_basis: "browse", books: [] });
      if (path === "/api/coverage/test-report/gaps" || path === "/api/coverage/another-report/gaps") {
        const id = path.split("/").at(-2);
        reads.push([activeDataset, id]);
        const result = { ...page([gapPosition], 1), id, dataset: activeDataset };
        return variant ? Response.json({ ...result, scan: { ...result.scan, variant: "linked" } }) : Response.json(result);
      }
      if (path === (variant ? "/api/coverage/variants/save" : "/api/coverage/save")) {
        attempts.push(request.body);
        if (attempts.length === 1) return save.promise;
        return variant
          ? Response.json({ ...variantCommand.expected })
          : Response.json({ command: baseCommand.command, lines: ["accepted-line"] });
      }
      if (path === "/api/coverage/variants/italian/white?dataset=B") {
        return Response.json({ dataset: "B", variants: [{ id: "linked", name: "Linked repertoire" }] });
      }
      if (path === "/api/coverage/variants/italian/white?dataset=A") return Response.json({ dataset: "A", variants: [] });
      if (path === "/api/openings/repertoires?dataset=A") {
        return Response.json([{ id: "italian", color: "white", example_line: "Italian in A" }]);
      }
      if (path === "/api/coverage/another-report/studied") return Response.json({ id: "another-report", studied: 0 });
      return coverageRead(path);
    });
    try {
      await view.render();
      await view.click("Coverage gaps");
      await view.click("Scan a repertoire");
      await view.click(variant ? "Retry same variant save" : "Retry same save");
      assert.deepEqual(attempts.map(body => JSON.parse(body)), [variant
        ? { draft: variantCommand.draft, command: variantCommand.command, dataset: "B" } : baseCommand]);
      await view.click("Browse");
      assert.equal(Boolean(view.document.querySelector('h2')?.textContent === "Repertoire gaps"), false);
      if (destination === "another report") values.set(draftKey, JSON.stringify({ ...draft, report: "another-report" }));
      if (destination === "another profile") {
        values.set("tempo-lean-gap-draft-v1:A", JSON.stringify(draft));
        activeDataset = "A";
      }
      await view.click("Coverage gaps");
      await view.click("Scan a repertoire");
      assert.deepEqual(reads, [["B", report],
        [activeDataset, destination === "another report" ? "another-report" : report]]);
      assert.ok(view.document.querySelector('a[href*="lichess.org"]'), "the replacement Gaps view has authorized its page");
      await act(async () => save.resolve(withheldPreview()));
      assert.equal(Boolean(view.document.querySelector('a[href*="lichess.org"]')), destination !== "same report");
      assert.equal(values.get(pendingKey), pending);
      if (destination === "same report") {
        await view.click(variant ? "Retry same variant save" : "Retry same save");
        for (let i = 0; i < 100 && values.has(pendingKey); i++) await act(async () => new Promise(resolve => setTimeout(resolve, 20)));
        assert.deepEqual(attempts, [attempts[0], attempts[0]]);
        assert.equal(values.has(pendingKey), false);
        const receiptKey = variant ? pendingKey + ".accepted" : draftKey + ".saved";
        assert.equal(JSON.parse(values.get(receiptKey)).command, "save-command");
      }
    } finally {
      await view.unmount();
    }
  });
}

for (const outcome of ["batch", "stale-batch", "interrupted-batch", "atomic", "recalculated-over-budget", "import-extend"]) test(`Coverage quick Confirm ${outcome}`, async t => {
  const values = new Map([[draftKey, JSON.stringify({ book: "italian/white", report: "test-report", index: 0 })]]);
  const view = await coverageView(values);
  const { document, window, click, button } = view;
  const priorScroll = window.HTMLElement.prototype.scrollIntoView;
  window.HTMLElement.prototype.scrollIntoView = () => {};
  t.after(() => { if (priorScroll) window.HTMLElement.prototype.scrollIntoView = priorScroll; else delete window.HTMLElement.prototype.scrollIntoView; });
  const saves = [];
  const previews = [];
  const reviewedBatch = ["batch", "stale-batch", "interrupted-batch"].includes(outcome);
  t.mock.method(globalThis, "fetch", async (path, request) => {
    if (path === "/api/coverage/test-report/gaps") return Response.json(page([gapPosition], 1));
    if (path.startsWith("/api/coverage/test-report/gap?")) return Response.json({ id: "test-report", ordinal: 0, dataset: "B", disclosure_basis: "test-basis", status: "ready" });
    if (path === "/api/openings/similar-moves") return review("ranked");
    if (path === "/api/openings/pgn" && outcome === "import-extend") return Response.json({
      main: { fen: route.fen, moves: ["e2e4", "e7e5", "g1f3", "b8c6", "f1c4"] },
      variations: [{ fen: route.fen, moves: ["e2e4", "e7e5", "g1f3", "d7d6", "f1c4"] }],
    });
    if (path === "/api/coverage/preview") {
      previews.push(JSON.parse(request.body));
      return Response.json({ command: "preview", new_replies: reviewedBatch ? 129 : 1, responses: [], conflicts: [], batched: reviewedBatch });
    }
    if (path === "/api/coverage/save") {
      saves.push(JSON.parse(request.body));
      if (outcome === "recalculated-over-budget") return Response.json({ code: "content_over_budget", error: "This continuation exceeds the quick-save budget." }, { status: 413 });
      if (outcome === "stale-batch") return Response.json({ code: "stale_gap", error: "The repertoire changed. Rescan and preview again." }, { status: 409 });
      if (outcome === "interrupted-batch" && saves.length === 1) return Response.json({ code: "writer_unavailable", error: "Retry the same save." }, { status: 503 });
      return Response.json({ command: "preview", lines: ["accepted-line"] });
    }
    if (path === "/api/coverage") return Response.json({ id: "test-report" });
    return coverageRead(path);
  });
  try {
    await view.render();
    await settleAnalysis();
    if (outcome === "import-extend") {
      await click("Paste PGN");
      await act(async () => { const field = document.querySelector('.analysis-pgn textarea'); field.value = "1. e4 e5 2. Nf3 Nc6 (2... d6 3. Bc4) 3. Bc4"; field.dispatchEvent(new window.Event("input", { bubbles: true })); });
      await click("Import PGN branches");
      await click("Show all legal moves");
      for (const san of ["Nf6", "d3"]) {
        const candidate = document.querySelector(`.analysis-move-row[data-san="${san}"]`);
        assert.ok(candidate, san);
        await act(async () => candidate.click());
      }
      assert.match(document.body.textContent, /5 added plies/);
      await click("Confirm and next");
      assert.match(previews[0].pgn, /3\.\.\. Nf6 4\. d3/);
      assert.match(previews[0].pgn, /\(2\.\.\. d6 3\. Bc4\)/);
    } else {
      await click("Show all legal moves");
      const candidate = document.querySelector('.analysis-move-row[data-san="Nf3"]');
      assert.ok(candidate);
      await act(async () => candidate.click());
      await click("Confirm Nf3 and next");
    }
    assert.equal(previews.length, 1);
    if (reviewedBatch) {
      assert.equal(saves.length, 0);
      assert.equal(values.has(draftKey + ".save"), false);
      assert.match(document.body.textContent, /requires a reviewed batch save/);
      assert.equal(button("Save to repertoire")?.disabled, false);
      await click("Save to repertoire");
      assert.equal(saves.length, 1);
      assert.equal(saves[0].atomic, undefined, "explicit reviewed batch saves use the normal batch contract");
      if (outcome === "stale-batch") {
        assert.match(document.body.textContent, /Rescan and preview again/);
        assert.equal(values.has(draftKey + ".save"), false);
        assert.equal(values.has(draftKey + ".saved"), false);
        assert.equal(button("Retry same save"), undefined);
        assert.match(JSON.parse(values.get(draftKey)).pgn, /Nf3/);
      } else if (outcome === "interrupted-batch") {
        assert.equal(values.has(draftKey + ".save"), true);
        await click("Retry same save");
        assert.deepEqual(saves, [saves[0], saves[0]]);
        assert.equal(values.has(draftKey + ".save"), false);
      }
    } else {
      assert.equal(saves.length, 1);
      assert.equal(saves[0].atomic, true, "quick Confirm must enforce the atomic write limit at save time");
      if (outcome === "recalculated-over-budget") {
        assert.match(document.body.textContent, /exceeds the quick-save budget/);
        assert.equal(values.has(draftKey + ".save"), false);
        assert.equal(button("Retry same save"), undefined);
        assert.match(JSON.parse(values.get(draftKey)).pgn, /Nf3/);
      }
    }
  } finally {
    await view.unmount();
  }
});

for (const linked of [false, true]) test(`scoped Coverage (${linked ? "linked variant" : "base"}) advances through retained gaps while the scan refresh is held`, async t => {
  const values = new Map([[draftKey, JSON.stringify({ book: "italian/white", report: "test-report", index: 0, through: 10,
    ...(linked ? { variant: "linked", variantDataset: "B" } : {}) })]]);
  const view = await coverageView(values);
  const { document, window, click, button } = view;
  const priorScroll = window.HTMLElement.prototype.scrollIntoView;
  window.HTMLElement.prototype.scrollIntoView = () => {};
  t.after(() => { if (priorScroll) window.HTMLElement.prototype.scrollIntoView = priorScroll; else delete window.HTMLElement.prototype.scrollIntoView; });
  const gaps = [gapPosition,
    { fen: "rnbqkbnr/pp1ppppp/8/2p5/4P3/8/PPPP1PPP/RNBQKBNR w KQkq - 0 2", moves: ["e2e4", "c7c5"], probability: .3 },
    { fen: "rnbqkbnr/ppp1pppp/8/3p4/4P3/8/PPPP1PPP/RNBQKBNR w KQkq - 0 2", moves: ["e2e4", "d7d5"], probability: .1 },
    { fen: "rnbqkbnr/pppp1ppp/4p3/8/4P3/8/PPPP1PPP/RNBQKBNR w KQkq - 0 2", moves: ["e2e4", "e7e6"], probability: .1 }];
  const scopedPage = (rows, id = "test-report") => {
    const result = page(rows, rows.length);
    return { ...result, id, scan: { ...result.scan, ...(linked ? { variant: "linked" } : {}) },
      ...(linked ? { variant_name: "Linked repertoire" } : {}) };
  };
  const address = save => linked ? save.draft.address : save.draft;
  const inspections = [];
  const scans = [];
  const saves = [];
  let refreshed = false;
  const wait = async (predicate, label) => {
    for (let i = 0; i < 150; i++) {
      if (predicate()) return;
      await act(async () => new Promise(resolve => setTimeout(resolve, 20)));
    }
    assert.fail(label + " : " + document.body.textContent);
  };
  t.mock.method(globalThis, "fetch", async (path, request) => {
    if (path === "/api/coverage/test-report/gaps") return Response.json(scopedPage(gaps));
    if (path === "/api/coverage/new-report/gaps") return Response.json(scopedPage([gaps[1], gaps[3]], "new-report"));
    if (path === "/api/coverage/new-report/studied") return Response.json({ id: "new-report", studied: 0 });
    if (path.includes("/gap?") && path.startsWith("/api/coverage/")) {
      const url = new URL(path, "http://localhost");
      const ordinal = Number(url.searchParams.get("ordinal"));
      const id = url.pathname.split("/")[3];
      inspections.push([id, ordinal]);
      return Response.json({ id, ordinal, dataset: "B", disclosure_basis: "test-basis",
        status: id === "test-report" && ordinal === 1 ? "stale" : "ready" });
    }
    if (path === "/api/openings/similar-moves") return review("ranked");
    if (linked && path === "/api/coverage/variants/italian/white?dataset=B") return Response.json({ dataset: "B", variants: [{ id: "linked", name: "Linked repertoire" }] });
    if (linked && path === "/api/coverage/variants/preview") {
      const body = JSON.parse(request.body);
      return Response.json({ command: `${body.address.report}-${body.address.gap}`, address: body.address,
        dataset: "B", draft: `digest-${body.address.gap}`, destination: "base", variant_name: "Linked repertoire" });
    }
    if (linked && path === "/api/coverage/variants/save") {
      const body = JSON.parse(request.body);
      saves.push(body);
      return Response.json({ command: body.command, address: body.draft.address, dataset: "B",
        draft: `digest-${body.draft.address.gap}`, destination: "base" });
    }
    if (path === "/api/coverage/preview") {
      const body = JSON.parse(request.body);
      return Response.json({ command: `${body.report}-${body.gap}`, responses: [], conflicts: [], new_replies: 1 });
    }
    if (path === "/api/coverage/save") {
      const body = JSON.parse(request.body);
      saves.push(body);
      return Response.json({ command: body.command, lines: ["accepted"] });
    }
    if (path === "/api/coverage") {
      const input = JSON.parse(request.body);
      return new Promise(resolve => scans.push({ input, finish: () => resolve(Response.json({ id: "new-report" })) }));
    }
    return coverageRead(path);
  });
  try {
    await view.render();
    await settleAnalysis();
    async function playAndSave(san) {
      await click("Show all legal moves");
      await act(async () => document.querySelector(`.analysis-move-row[data-san="${san}"]`).click());
      await click(`Confirm ${san} and next`);
    }
    await playAndSave("Nf3");
    await wait(() => document.body.textContent.includes("Gap 3 of 4") && button("Show all legal moves"), "next valid gap before scan is released");
    assert.deepEqual(inspections, [["test-report", 1], ["test-report", 2]]);
    assert.equal(scans.length, 1);
    await playAndSave("exd5");
    await wait(() => document.body.textContent.includes("Gap 4 of 4") && button("Show all legal moves"), "another gap while refresh is held");
    assert.equal(scans.length, 1, "an aborted scan still owns its physical slot");
    assert.deepEqual(saves.map(save => address(save).gap), [0, 2]);
    await act(async () => scans[0].finish());
    assert.equal(scans.length, 2, "admit the latest refresh after the stale delivery settles");
    assert.deepEqual(scans[1].input, { ...scopedPage(gaps).scan, dataset: "B" });
    await click("Show all legal moves");
    await act(async () => document.querySelector('.analysis-move-row[data-san="d4"]').click());
    assert.match(document.body.textContent, /1 added plies.*d4/);
    await act(async () => { scans[1].finish(); refreshed = true; });
    await wait(() => refreshed && !document.body.textContent.includes("Refreshing the repertoire scan"), "background result");
    assert.match(document.body.textContent, /Gap 4 of 4/);
    assert.match(document.body.textContent, /1 added plies.*d4/);
    // Confirm the active draft first; the refreshed order becomes effective at navigation.
    await click("Confirm d4 and next");
    await wait(() => document.body.textContent.includes("Gap 1 of 2"), "next candidate from refreshed report");
    assert.deepEqual(saves.map(save => [address(save).report, address(save).gap]), [["test-report", 0], ["test-report", 2], ["test-report", 3]]);
    assert.ok(inspections.some(([id, ordinal]) => id === "new-report" && ordinal === 0));
  } finally {
    for (const scan of scans) scan.finish();
    await view.unmount();
  }
});

for (const linked of [false, true]) test(`scoped Coverage preserves a ${linked ? "linked variant" : "base"} draft when its retained gap closes`, async t => {
  const pgn = "1. e4 e5 2. Bb5";
  const values = new Map([[draftKey, JSON.stringify({ book: "italian/white", report: "test-report", index: 0,
    ...(linked ? { variant: "linked", variantDataset: "B" } : { pgn }) })]]);
  const view = await coverageView(values);
  const { document, window } = view;
  window.HTMLElement.prototype.scrollIntoView = () => {};
  const gaps = [gapPosition, { fen: "rnbqkbnr/pp1ppppp/8/2p5/4P3/8/PPPP1PPP/RNBQKBNR w KQkq - 0 2",
    moves: ["e2e4", "c7c5"], probability: .2 }];
  let stale = !linked;
  const inspected = [];
  t.mock.method(globalThis, "fetch", async path => {
    if (path === "/api/coverage/test-report/gaps") {
      const value = page(gaps, gaps.length);
      return Response.json({ ...value, stale, scan: { ...value.scan, ...(linked ? { variant: "linked" } : {}) } });
    }
    if (path.includes("/gap?")) {
      const ordinal = Number(new URL(path, "http://localhost").searchParams.get("ordinal"));
      inspected.push(ordinal);
      return Response.json({ id: "test-report", dataset: "B", disclosure_basis: "test-basis", ordinal,
        status: ordinal === 0 ? "stale" : "ready" });
    }
    if (path === "/api/coverage/variants/italian/white?dataset=B" && linked) return Response.json({ dataset: "B", variants: [{ id: "linked", name: "Linked repertoire" }] });
    if (path === "/api/openings/similar-moves") return review("ranked");
    return coverageRead(path);
  });
  try {
    await view.render();
    await settleAnalysis();
    if (linked) {
      await view.click("Show all legal moves");
      await act(async () => document.querySelector('.analysis-move-row[data-san="Nf3"]').click());
      await view.click("Return to gap");
      await view.click("Paste PGN");
      const input = document.querySelector(".analysis-pgn textarea");
      assert.ok(input);
      await act(async () => { input.value = pgn; input.dispatchEvent(new window.Event("input", { bubbles: true })); });
      stale = true;
      for (const hidden of [true, false]) await act(async () => {
        view.setHidden(hidden);
        document.dispatchEvent(new window.Event("visibilitychange"));
      });
      await settleAnalysis();
    }
    assert.deepEqual(inspected, [0]);
    assert.equal(document.querySelector(".retained-gap-draft")?.textContent, pgn);
    if (linked) assert.match(document.querySelector(".retained-gap-branches")?.textContent ?? "", /Nf3/);
    assert.equal(JSON.parse(values.get(draftKey)).index, 0);
    assert.match(document.body.textContent, /unsaved draft is retained/);
    await view.click("Discard draft and continue");
    await settleAnalysis();
    assert.deepEqual(inspected, [0, 1]);
    assert.equal(JSON.parse(values.get(draftKey)).index, 1);
  } finally { await view.unmount(); }
});

for (const direction of ["Previous gap", "Skip"]) test(`scoped Coverage ${direction} keeps the authorized off-page order after refresh`, async t => {
  const values = new Map([[draftKey, JSON.stringify({ book: "italian/white", report: "test-report", index: 39, through: 10 })]]);
  const view = await coverageView(values);
  const { document, window, click, button } = view;
  window.HTMLElement.prototype.scrollIntoView = () => {};
  const offPage = { fen: "rnbqkbnr/pp1ppppp/8/2p5/4P3/8/PPPP1PPP/RNBQKBNR w KQkq - 0 2", moves: ["e2e4", "c7c5"], probability: .3 };
  const secondPage = Array(20).fill(offPage);
  secondPage[8] = { fen: "rnbqkbnr/ppp1pppp/8/3p4/4P3/8/PPPP1PPP/RNBQKBNR w KQkq - 0 2", moves: ["e2e4", "d7d5"], probability: .3 };
  secondPage[10] = { fen: "rnbqkbnr/pppp1ppp/4p3/8/4P3/8/PPPP1PPP/RNBQKBNR w KQkq - 0 2", moves: ["e2e4", "e7e6"], probability: .3 };
  secondPage[11] = { fen: "rnbqkbnr/ppp1pppp/3p4/8/4P3/8/PPPP1PPP/RNBQKBNR w KQkq - 0 2", moves: ["e2e4", "d7d6"], probability: .3 };
  const scan = Promise.withResolvers();
  const inspected = [];
  let refreshedPages = 0;
  t.mock.method(globalThis, "fetch", async (path, request) => {
    if (path === "/api/coverage/test-report/gaps") return Response.json(page(Array(30).fill(gapPosition), 50));
    if (path === "/api/coverage/test-report/gaps?offset=30") return Response.json(page(secondPage, 50));
    if (path === "/api/coverage/new-report/gaps") {
      refreshedPages++;
      return Response.json({ ...page(Array(30).fill(gapPosition), 50), id: "new-report" });
    }
    if (path.includes("/gap?")) {
      const url = new URL(path, "http://localhost");
      const id = url.pathname.split("/")[3];
      const ordinal = Number(url.searchParams.get("ordinal"));
      inspected.push([id, ordinal]);
      return Response.json({ id, ordinal, dataset: "B", disclosure_basis: "test-basis", status: "ready" });
    }
    if (path === "/api/openings/similar-moves") return review("ranked");
    if (path === "/api/coverage/preview") return Response.json({ command: "saved-off-page", responses: [], conflicts: [], new_replies: 1 });
    if (path === "/api/coverage/save") return Response.json({ command: "saved-off-page", lines: ["saved-line"] });
    if (path === "/api/coverage") return scan.promise;
    return coverageRead(path);
  });
  const waitFor = async index => {
    for (let i = 0; i < 100; i++) {
      if (JSON.parse(values.get(draftKey)).index === index && button("Show all legal moves")) return;
      await act(async () => new Promise(resolve => setTimeout(resolve, 20)));
    }
    assert.fail(`Gap rank ${index} unavailable: ${document.body.textContent}`);
  };
  try {
    await view.render();
    await waitFor(39);
    await click("Show all legal moves");
    await act(async () => document.querySelector('.analysis-move-row[data-san="Nc3"]').click());
    await click("Confirm Nc3 and next");
    await waitFor(40);
    // Before publication, the saved rank 39 is passed in either direction.
    await click(direction);
    await waitFor(direction === "Previous gap" ? 38 : 41);
    await click(direction === "Previous gap" ? "Skip" : "Previous gap");
    await waitFor(40);
    assert.equal(refreshedPages, 0);
    await act(async () => scan.resolve(Response.json({ id: "new-report" })));
    assert.equal(refreshedPages, 1);
    assert.equal(button(direction)?.disabled, false);
    await click(direction);
    const next = direction === "Previous gap" ? 38 : 41;
    await waitFor(next);
    assert.equal(JSON.parse(values.get(draftKey)).report, "test-report");
    assert.deepEqual(inspected.at(-1), ["test-report", next]);
  } finally {
    scan.resolve(Response.json({ id: "new-report" }));
    await view.unmount();
  }
});

for (const held of ["page", "inspection"]) test(`scoped Coverage closes a stale retained Previous candidate at refreshed rank zero (held ${held})`, async t => {
  const values = new Map([[draftKey, JSON.stringify({ book: "italian/white", report: "test-report", index: 39, through: 10 })]]);
  const view = await coverageView(values);
  const { document, window, click, button } = view;
  window.HTMLElement.prototype.scrollIntoView = () => {};
  const offPage = { fen: "rnbqkbnr/pp1ppppp/8/2p5/4P3/8/PPPP1PPP/RNBQKBNR w KQkq - 0 2", moves: ["e2e4", "c7c5"], probability: .3 };
  const firstRefreshed = { fen: "rnbqkbnr/ppp1pppp/8/3p4/4P3/8/PPPP1PPP/RNBQKBNR w KQkq - 0 2", moves: ["e2e4", "d7d5"], probability: .3 };
  const secondPage = Array(20).fill(offPage);
  secondPage[8] = firstRefreshed;
  const scan = Promise.withResolvers();
  const previousPage = Promise.withResolvers();
  const previousInspection = Promise.withResolvers();
  let previousRead = false;
  let refreshedPages = 0;
  const inspected = [];
  t.mock.method(globalThis, "fetch", async (path, request) => {
    if (path === "/api/coverage/test-report/gaps") return Response.json(page(Array(30).fill(gapPosition), 50));
    if (path === "/api/coverage/test-report/gaps?offset=30") {
      if (JSON.parse(values.get(draftKey)).index === 38) {
        previousRead = true;
        if (held === "page") return previousPage.promise;
      }
      return Response.json(page(secondPage, 50));
    }
    if (path === "/api/coverage/new-report/gaps") {
      refreshedPages++;
      return Response.json({ ...page([firstRefreshed, ...Array(29).fill(gapPosition)], 50), id: "new-report" });
    }
    if (path.includes("/gap?")) {
      const url = new URL(path, "http://localhost");
      const id = url.pathname.split("/")[3];
      const ordinal = Number(url.searchParams.get("ordinal"));
      inspected.push([id, ordinal]);
      if (held === "inspection" && ordinal === 38) return previousInspection.promise;
      return Response.json({ id, ordinal, dataset: "B", disclosure_basis: "test-basis", status: ordinal === 38 ? "stale" : "ready" });
    }
    if (path === "/api/openings/similar-moves") return review("ranked");
    if (path === "/api/coverage/preview") return Response.json({ command: "saved-off-page", responses: [], conflicts: [], new_replies: 1 });
    if (path === "/api/coverage/save") return Response.json({ command: "saved-off-page", lines: ["saved-line"] });
    if (path === "/api/coverage") return scan.promise;
    return coverageRead(path);
  });
  const waitFor = async predicate => {
    for (let i = 0; i < 100; i++) {
      if (predicate()) return;
      await act(async () => new Promise(resolve => setTimeout(resolve, 20)));
    }
    assert.fail(document.body.textContent);
  };
  try {
    await view.render();
    await waitFor(() => Boolean(button("Show all legal moves")));
    await click("Show all legal moves");
    await act(async () => document.querySelector('.analysis-move-row[data-san="Nc3"]').click());
    await click("Confirm Nc3 and next");
    await waitFor(() => JSON.parse(values.get(draftKey)).index === 40 && button("Show all legal moves"));
    await click("Previous gap");
    await waitFor(() => previousRead);
    if (held === "inspection") await waitFor(() => inspected.some(([id, rank]) => id === "test-report" && rank === 38));
    assert.equal(JSON.parse(values.get(draftKey)).index, 38);
    await act(async () => scan.resolve(Response.json({ id: "new-report" })));
    assert.equal(refreshedPages, 1);
    if (held === "page") await act(async () => previousPage.resolve(Response.json(page(secondPage, 50))));
    else await act(async () => previousInspection.resolve(Response.json({ id: "test-report", ordinal: 38, dataset: "B", disclosure_basis: "test-basis", status: "stale" })));
    assert.deepEqual(inspected.filter(([id, rank]) => id === "test-report" && rank === 38), [["test-report", 38]]);
    assert.deepEqual(inspected.at(-1), ["test-report", 38]);
    assert.equal(JSON.parse(values.get(draftKey)).report, "new-report");
    assert.equal(JSON.parse(values.get(draftKey)).index, null);
    assert.equal(button("Show all legal moves"), undefined);
    assert.equal(button("Work on next gap")?.disabled, false);
  } finally {
    scan.resolve(Response.json({ id: "new-report" }));
    previousPage.resolve(Response.json(page(secondPage, 50)));
    previousInspection.resolve(Response.json({ id: "test-report", ordinal: 38, dataset: "B", disclosure_basis: "test-basis", status: "stale" }));
    await view.unmount();
  }
});

for (const linked of [false, true]) for (const stage of linked ? ["preview", "save", "editor-preview", "editor-compare"] : ["preview", "save"]) test(`scoped Coverage invalidates checked ${linked ? "linked" : "base"} proof on stale ${stage}`, async t => {
  const values = new Map([[draftKey, JSON.stringify({ book: "italian/white", report: "test-report", index: 0, through: 10,
    ...(linked ? { variant: "linked", variantDataset: "B" } : {}) })]]);
  const view = await coverageView(values);
  const { document, window, click, button } = view;
  window.HTMLElement.prototype.scrollIntoView = () => {};
  const second = { fen: "rnbqkbnr/pp1ppppp/8/2p5/4P3/8/PPPP1PPP/RNBQKBNR w KQkq - 0 2", moves: ["e2e4", "c7c5"], probability: .3 };
  let filled = false;
  const inspected = [];
  let saves = 0;
  let discards = 0;
  const stale = () => {
    filled = true;
    return Response.json({ code: "stale_gap", error: "The repertoire changed. Rescan and preview again." }, { status: 409 });
  };
  t.mock.method(globalThis, "fetch", async (path, request) => {
    if (path === "/api/coverage/test-report/gaps") {
      const value = page([gapPosition, second], 2);
      return Response.json({ ...value, stale: true, scan: { ...value.scan, ...(linked ? { variant: "linked" } : {}) } });
    }
    if (path.includes("/gap?")) {
      const ordinal = Number(new URL(path, "http://localhost").searchParams.get("ordinal"));
      inspected.push(ordinal);
      return Response.json({ id: "test-report", dataset: "B", disclosure_basis: "test-basis", ordinal,
        status: filled && ordinal === 0 ? "stale" : "ready" });
    }
    if (path === "/api/coverage/variants/italian/white?dataset=B" && linked) return Response.json({ dataset: "B", variants: [{ id: "linked", name: "Linked repertoire" }] });
    if (path === "/api/openings/similar-moves") return review("ranked");
    if (path === "/api/coverage/preview" || path === "/api/coverage/variants/preview") {
      if (stage === "preview" || stage === "editor-preview") return stale();
      const draft = JSON.parse(request.body);
      return Response.json(linked ? { command: "linked-command", address: draft.address, dataset: "B", draft: "digest", destination: "base", variant_name: "Linked repertoire", comparison: stage === "editor-compare" }
        : { command: "base-command", responses: [], conflicts: [], new_replies: 1 });
    }
    if (path === "/api/coverage/variants/compare") return stale();
    if (path === "/api/coverage/save" || path === "/api/coverage/variants/save") {
      const body = JSON.parse(request.body);
      if (body.discard) {
        discards++;
        return Response.json({ discarded: true, command: body.discard.command, dataset: "B", draft: "digest", address: body.discard.draft.address });
      }
      saves++;
      return stale();
    }
    return coverageRead(path);
  });
  try {
    await view.render();
    await settleAnalysis();
    assert.deepEqual(inspected, [0]);
    if (stage.startsWith("editor-")) {
      const editor = [...document.querySelectorAll("fieldset")].find(field => field.querySelector("legend")?.textContent === "Fill this gap");
      const textarea = editor.querySelector("textarea");
      await act(async () => { textarea.value = "1. e4 e5 2. Nf3"; textarea.dispatchEvent(new window.Event("input", { bubbles: true })); });
      await act(async () => [...editor.querySelectorAll("button")].find(item => item.textContent === "Preview").click());
      if (stage === "editor-compare") await click("Compare with Stockfish");
    } else {
      await click("Show all legal moves");
      await act(async () => document.querySelector('.analysis-move-row[data-san="Nf3"]').click());
      await click("Confirm Nf3 and next");
    }
    await settleAnalysis();
    assert.deepEqual(inspected, [0, 0]);
    assert.equal(saves, stage === "save" ? 1 : 0);
    assert.match(document.querySelector(".retained-gap-draft")?.textContent ?? "", /Nf3/);
    assert.equal(button("Show all legal moves"), undefined);
    assert.equal(JSON.parse(values.get(draftKey)).index, 0);
    if (linked && stage === "save") {
      assert.equal(button("Discard draft and continue")?.disabled, true);
      assert.equal(button("Retry same variant save")?.disabled, false);
      await click("Discard pending variant save");
      assert.equal(discards, 1);
      assert.equal(button("Retry same variant save"), undefined);
    }
    assert.equal(button("Discard draft and continue")?.disabled, false);
    await click("Discard draft and continue");
    await settleAnalysis();
    assert.deepEqual(inspected, [0, 0, 1]);
    assert.equal(JSON.parse(values.get(draftKey)).index, 1);
  } finally { await view.unmount(); }
});

test("scoped Coverage rechecks a peer variant journal before advancing on stale inspection", async t => {
  const address = { kind: "gap", report: "test-report", gap: 0 };
  const pgn = "1. e4 e5 2. Nf3";
  const pending = { draft: { address, pgn }, command: "peer-command", expected: {
    address, dataset: "B", command: "peer-command", draft: "peer-digest", destination: "variant",
  } };
  const journalKey = "tempo-lean-variant-save-v1:B";
  const values = new Map([[draftKey, JSON.stringify({ book: "italian/white", report: "test-report", index: 0, variant: "linked", variantDataset: "B" })]]);
  const view = await coverageView(values);
  const { document, window, click, button } = view;
  window.HTMLElement.prototype.scrollIntoView = () => {};
  const inspection = Promise.withResolvers();
  const inspected = [];
  const discards = [];
  const second = { fen: "rnbqkbnr/pp1ppppp/8/2p5/4P3/8/PPPP1PPP/RNBQKBNR w KQkq - 0 2", moves: ["e2e4", "c7c5"], probability: .3 };
  t.mock.method(globalThis, "fetch", async (path, request) => {
    if (path === "/api/coverage/test-report/gaps") {
      const result = page([gapPosition, second], 2);
      return Response.json({ ...result, stale: true, scan: { ...result.scan, variant: "linked" } });
    }
    if (path.includes("/gap?")) {
      const ordinal = Number(new URL(path, "http://localhost").searchParams.get("ordinal"));
      inspected.push(ordinal);
      return ordinal === 0 ? inspection.promise : Response.json({ id: "test-report", dataset: "B", disclosure_basis: "test-basis", ordinal, status: "ready" });
    }
    if (path === "/api/coverage/variants/italian/white?dataset=B") return Response.json({ dataset: "B", variants: [{ id: "linked", name: "Linked repertoire" }] });
    if (path === "/api/openings/similar-moves") return review("ranked");
    if (path === "/api/coverage/variants/save") {
      const body = JSON.parse(request.body);
      discards.push(body.discard);
      return Response.json({ discarded: true, command: pending.command, dataset: "B", draft: pending.expected.draft, address });
    }
    return coverageRead(path);
  });
  try {
    await view.render();
    await settleAnalysis();
    assert.deepEqual(inspected, [0]);
    await act(async () => {
      values.set(journalKey, JSON.stringify(pending));
      const event = new window.Event("storage");
      Object.defineProperty(event, "key", { value: journalKey });
      window.dispatchEvent(event);
    });
    assert.equal(button("Retry same variant save")?.disabled, false);
    await act(async () => inspection.resolve(Response.json({ id: "test-report", dataset: "B", disclosure_basis: "test-basis", ordinal: 0, status: "stale" })));
    assert.deepEqual(inspected, [0]);
    assert.equal(JSON.parse(values.get(draftKey)).index, 0);
    assert.equal(document.querySelector(".retained-gap-draft")?.textContent, pgn);
    assert.equal(values.get(journalKey), JSON.stringify(pending));
    assert.equal(button("Discard draft and continue")?.disabled, true);
    assert.equal(button("Retry same variant save")?.disabled, false);
    await click("Discard pending variant save");
    assert.deepEqual(discards, [{ draft: pending.draft, command: pending.command, dataset: "B" }]);
    assert.equal(values.has(journalKey), false);
    assert.equal(button("Discard draft and continue")?.disabled, false);
    await click("Discard draft and continue");
    await settleAnalysis();
    assert.deepEqual(inspected, [0, 1]);
    assert.equal(JSON.parse(values.get(draftKey)).index, 1);
  } finally {
    inspection.resolve(Response.json({ id: "test-report", dataset: "B", disclosure_basis: "test-basis", ordinal: 0, status: "stale" }));
    await view.unmount();
  }
});

for (const recovery of ["held receipt", "denied fingerprint", "reloaded receipt", "legacy acknowledgement"]) test(`scoped Coverage preserves a newer same-address base draft after ${recovery}`, async t => {
  const heldReceipt = ["held receipt", "denied fingerprint"].includes(recovery);
  const original = "1. e4 e5 2. Nf3";
  const newer = "1. e4 e5 2. Bb5";
  const values = new Map([[draftKey, JSON.stringify({ book: "italian/white", report: "test-report", index: 0, pgn: heldReceipt ? original : newer })]]);
  if (!heldReceipt) {
    const receipt = { command: "accepted-old", report: "test-report", gap: 0, previous: 0 };
    if (recovery === "reloaded receipt") {
      const digest = await crypto.subtle.digest("SHA-256", new TextEncoder().encode(JSON.stringify([original, null, []])));
      receipt.draftDigest = [...new Uint8Array(digest)].map(byte => byte.toString(16).padStart(2, "0")).join("");
    }
    values.set(draftKey + ".saved", JSON.stringify(receipt));
  }
  let deniedWrites = 0;
  const view = await coverageView(values, { beforeStorageWrite: (key, value) => {
    if (recovery === "denied fingerprint" && key === draftKey + ".saved" && Object.hasOwn(JSON.parse(value), "draftDigest")) {
      deniedWrites++;
      throw new Error("Optional fingerprint exceeds remaining storage");
    }
  } });
  const { document, window, click, button } = view;
  window.HTMLElement.prototype.scrollIntoView = () => {};
  const save = Promise.withResolvers();
  const refresh = Promise.withResolvers();
  const saves = [];
  const inspected = [];
  let refreshes = 0;
  const second = { fen: "rnbqkbnr/pp1ppppp/8/2p5/4P3/8/PPPP1PPP/RNBQKBNR w KQkq - 0 2", moves: ["e2e4", "c7c5"], probability: .3 };
  t.mock.method(globalThis, "fetch", async (path, request) => {
    if (path === "/api/coverage/test-report/gaps") return Response.json(page([gapPosition, second], 2));
    if (path === "/api/coverage/preview") return Response.json({ command: "accepted-old", responses: [], conflicts: [], new_replies: 1 });
    if (path === "/api/coverage/save") {
      saves.push(JSON.parse(request.body));
      return save.promise;
    }
    if (path === "/api/coverage") { refreshes++; return refresh.promise; }
    if (path.includes("/gap?")) {
      const ordinal = Number(new URL(path, "http://localhost").searchParams.get("ordinal"));
      inspected.push(ordinal);
      return Response.json({ id: "test-report", dataset: "B", disclosure_basis: "test-basis", ordinal, status: "ready" });
    }
    if (path === "/api/openings/similar-moves") return review("ranked");
    return coverageRead(path);
  });
  try {
    await view.render();
    await settleAnalysis();
    if (heldReceipt) {
      await click("Preview");
      await click("Save to repertoire");
      assert.equal(saves.length, 1);
      assert.equal(saves[0].draft.pgn, original);
      await act(async () => {
        values.set(draftKey, JSON.stringify({ ...JSON.parse(values.get(draftKey)), pgn: newer }));
        const event = new window.Event("storage");
        Object.defineProperty(event, "key", { value: draftKey });
        window.dispatchEvent(event);
      });
      await act(async () => save.resolve(Response.json({ command: "accepted-old", lines: ["accepted-line"] })));
      await settleAnalysis();
      assert.equal(values.has(draftKey + ".save"), false);
      const receipt = JSON.parse(values.get(draftKey + ".saved"));
      if (recovery === "denied fingerprint") {
        assert.equal(deniedWrites, 1);
        assert.equal(Object.hasOwn(receipt, "draftDigest"), false);
        assert.deepEqual(receipt, { command: "accepted-old", report: "test-report", gap: 0, replacement: false, previous: 0 });
      } else assert.match(receipt.draftDigest, /^[0-9a-f]{64}$/);
    }
    assert.equal(JSON.parse(values.get(draftKey + ".saved")).command, "accepted-old");
    assert.doesNotMatch(values.get(draftKey + ".saved"), /Nf3|Bb5/);
    assert.equal(JSON.parse(values.get(draftKey)).pgn, newer);
    assert.equal(JSON.parse(values.get(draftKey)).index, 0);
    assert.equal(document.querySelector(".retained-gap-draft")?.textContent, newer);
    assert.equal(button("Show all legal moves"), undefined);
    assert.deepEqual(inspected, []);
    assert.equal(refreshes, 0);
    await click("Discard draft and continue");
    await settleAnalysis();
    assert.equal(JSON.parse(values.get(draftKey)).index, 1);
    assert.equal(JSON.parse(values.get(draftKey)).pgn, "");
    assert.equal(JSON.parse(values.get(draftKey + ".saved")).command, "accepted-old");
    assert.deepEqual(inspected, [1]);
    assert.equal(refreshes, 1);
  } finally {
    save.resolve(Response.json({ command: "accepted-old", lines: ["accepted-line"] }));
    refresh.resolve(Response.json({ id: "test-report" }));
    await view.unmount();
  }
});

for (const [linked, pasted, legacy] of [[false, false, false], [false, true, false], [true, false, false], [true, true, false], [true, true, true]]) test(`scoped Coverage preserves a newer ${linked ? "linked" : "base"} board branch after peer receipt (${legacy ? "legacy receipt" : pasted ? "accepted pasted text" : "board only"})`, async t => {
  const acceptedPgn = "1. e4 e5 2. Nf3";
  const values = new Map([[draftKey, JSON.stringify({ book: "italian/white", report: "test-report", index: 0, pgn: "",
    ...(linked ? { variant: "linked", variantDataset: "B" } : {}) })]]);
  const receiptKey = linked ? "tempo-lean-variant-save-v1:B.accepted" : draftKey + ".saved";
  const view = await coverageView(values);
  const { document, window, click, button } = view;
  window.HTMLElement.prototype.scrollIntoView = () => {};
  const refresh = Promise.withResolvers();
  const inspected = [];
  const second = { fen: "rnbqkbnr/pp1ppppp/8/2p5/4P3/8/PPPP1PPP/RNBQKBNR w KQkq - 0 2", moves: ["e2e4", "c7c5"], probability: .3 };
  t.mock.method(globalThis, "fetch", async path => {
    if (path === "/api/coverage/test-report/gaps") {
      const result = page([gapPosition, second], 2);
      return Response.json({ ...result, scan: { ...result.scan, ...(linked ? { variant: "linked" } : {}) } });
    }
    if (linked && path === "/api/coverage/variants/italian/white?dataset=B") return Response.json({ dataset: "B", variants: [{ id: "linked", name: "Linked repertoire" }] });
    if (path === "/api/coverage") return refresh.promise;
    if (path.includes("/gap?")) {
      const ordinal = Number(new URL(path, "http://localhost").searchParams.get("ordinal"));
      inspected.push(ordinal);
      return Response.json({ id: "test-report", dataset: "B", disclosure_basis: "test-basis", ordinal, status: "ready" });
    }
    if (path === "/api/openings/similar-moves") return review("ranked");
    return coverageRead(path);
  });
  try {
    await view.render();
    await settleAnalysis();
    await click("Show all legal moves");
    await act(async () => document.querySelector('.analysis-move-row[data-san="Bb5"]').click());
    assert.match(document.body.textContent, /1 added plies/);
    if (pasted) {
      await click("Return to gap");
      await click("Paste PGN");
      const input = document.querySelector(".analysis-pgn textarea");
      await act(async () => { input.value = acceptedPgn; input.dispatchEvent(new window.Event("input", { bubbles: true })); });
    }
    if (!linked) assert.equal(JSON.parse(values.get(draftKey)).pgn, pasted ? acceptedPgn : "");
    const digest = await crypto.subtle.digest("SHA-256", new TextEncoder().encode(JSON.stringify([acceptedPgn, null, []])));
    const draftDigest = [...new Uint8Array(digest)].map(byte => byte.toString(16).padStart(2, "0")).join("");
    await act(async () => {
      if (linked && !legacy) values.set(receiptKey + ".draft", JSON.stringify({ command: "peer-accepted", digest: draftDigest }));
      values.set(receiptKey, JSON.stringify(linked ? { command: "peer-accepted", address: { kind: "gap", report: "test-report", gap: 0 }, dataset: "B", draft: "peer-draft", destination: "variant" }
        : { command: "peer-accepted", report: "test-report", gap: 0, previous: 0, draftDigest }));
      const event = new window.Event("storage");
      Object.defineProperty(event, "key", { value: receiptKey });
      window.dispatchEvent(event);
    });
    await settleAnalysis();
    assert.equal(JSON.parse(values.get(draftKey)).index, 0);
    assert.equal(JSON.parse(values.get(receiptKey)).command, "peer-accepted");
    assert.match(document.querySelector(".retained-gap-branches")?.textContent ?? "", /Bb5/);
    assert.equal(document.querySelector(".retained-gap-draft")?.textContent ?? null, legacy ? acceptedPgn : null);
    assert.equal(button("Show all legal moves"), undefined);
    assert.deepEqual(inspected, []);
    await click("Discard draft and continue");
    await settleAnalysis();
    assert.equal(JSON.parse(values.get(draftKey)).index, 1);
    assert.deepEqual(inspected, [1]);
  } finally {
    refresh.resolve(Response.json({ id: "test-report" }));
    await view.unmount();
  }
});

for (const allowed of [true, false]) test(`scoped Coverage waits for the independently addressed nested editor after peer acceptance (${allowed ? "authorized" : "unavailable"})`, async t => {
  const values = new Map([[draftKey, JSON.stringify({ book: "italian/white", report: "test-report", index: 0 })]]);
  const view = await coverageView(values, { nestedEditor: true });
  const { document, window, click, button } = view;
  window.HTMLElement.prototype.scrollIntoView = () => {};
  const target = { card: "saved-example", version: "v1" };
  const edited = { kind: "editable", dataset: "B", id: "opened-line", name: "Saved comparison", ply: 2, start_at: 0,
    repertoire_id: "italian", color: "white", revision: 3, route: { ...route, moves: ["e2e4", "e7e5", "g1f3"] } };
  const second = { fen: "rnbqkbnr/pp1ppppp/8/2p5/4P3/8/PPPP1PPP/RNBQKBNR w KQkq - 0 2", moves: ["e2e4", "c7c5"], probability: .3 };
  const reopen = Promise.withResolvers();
  const refresh = Promise.withResolvers();
  let editorReads = 0;
  let analysisReads = 0;
  const inspected = [];
  const input = () => document.querySelector(".opening-line-editor .analysis-pgn textarea");
  t.mock.method(globalThis, "fetch", async (path, request) => {
    if (path === "/api/coverage/test-report/gaps") return Response.json(page([gapPosition, second], 2));
    if (path === "/api/coverage") return refresh.promise;
    if (path.includes("/gap?")) {
      const ordinal = Number(new URL(path, "http://localhost").searchParams.get("ordinal"));
      inspected.push(ordinal);
      return Response.json({ id: "test-report", dataset: "B", disclosure_basis: "test-basis", ordinal, status: "ready" });
    }
    if (path === "/api/openings/repertoires?dataset=B&learner_color=white") return coverageRead("/api/openings/repertoires?dataset=B");
    if (path === "/api/openings/similar-moves") {
      analysisReads++;
      const body = JSON.parse(request.body);
      if (!body.nearby) return review("ranked");
      return Response.json({ status: "ranked", coverage: { kind: "gap" }, nearby: [{ first_move: "g1f3", san: "Nf3", distance: 2,
        target, example: { fen: gapPosition.fen, position_id: "other" } }] });
    }
    if (path.startsWith("/api/openings/edit?")) {
      editorReads++;
      return editorReads === 1 ? Response.json(edited) : reopen.promise;
    }
    return coverageRead(path);
  });
  try {
    await view.render();
    await settleAnalysis();
    await click("Similar positions");
    await settleAnalysis();
    await click("Nf3 · Distance 2");
    await click("Edit similar reply");
    await settleAnalysis();
    assert.equal(editorReads, 1);
    await act(async () => [...document.querySelectorAll(".opening-line-editor button")].find(node => node.textContent.trim() === "Paste PGN").click());
    const nestedPgn = "2. Bb5 Nc6";
    await act(async () => { input().value = nestedPgn; input().dispatchEvent(new window.Event("input", { bubbles: true })); });
    assert.equal(input().value, nestedPgn);
    const readsBeforeReceipt = analysisReads;
    await act(async () => {
      values.set(draftKey + ".saved", JSON.stringify({ command: "accepted-peer", report: "test-report", gap: 0, previous: 0 }));
      const event = new window.Event("storage");
      Object.defineProperty(event, "key", { value: draftKey + ".saved" });
      window.dispatchEvent(event);
    });
    await settleAnalysis();
    assert.equal(JSON.parse(values.get(draftKey)).index, 0);
    assert.equal(document.querySelector(".priority-analysis-workspace"), null);
    assert.equal(input(), null, "the independently addressed editor waits for fresh authorization after receipt");
    assert.equal(editorReads, 2);
    assert.equal(analysisReads, readsBeforeReceipt, "no stale outer analysis starts while the nested owner reauthorizes");
    assert.deepEqual(inspected, []);
    await act(async () => reopen.resolve(Response.json(allowed ? edited : { kind: "unavailable" })));
    if (allowed) assert.equal(input()?.value || input()?.defaultValue, nestedPgn);
    else {
      assert.equal(input(), null);
      assert.doesNotMatch(document.body.textContent, /Saved comparison|Bb5 Nc6/);
      assert.equal(JSON.parse(values.get(draftKey)).index, 0);
    }
    await click("Back to comparison");
    await settleAnalysis();
    assert.equal(JSON.parse(values.get(draftKey)).index, 1);
    assert.deepEqual(inspected, [1]);
  } finally {
    reopen.resolve(Response.json(edited));
    refresh.resolve(Response.json({ id: "test-report" }));
    await view.unmount();
  }
});

test("scoped Coverage refreshes retained stale PGN before discarding a newer peer draft", async t => {
  const original = "1. e4 e5 2. Nf3";
  const newer = "1. e4 e5 2. Bb5";
  const values = new Map([[draftKey, JSON.stringify({ book: "italian/white", report: "test-report", index: 0, pgn: original })]]);
  const view = await coverageView(values);
  const { document, window, click } = view;
  window.HTMLElement.prototype.scrollIntoView = () => {};
  const second = { fen: "rnbqkbnr/pp1ppppp/8/2p5/4P3/8/PPPP1PPP/RNBQKBNR w KQkq - 0 2", moves: ["e2e4", "c7c5"], probability: .3 };
  const inspected = [];
  t.mock.method(globalThis, "fetch", async path => {
    if (path === "/api/coverage/test-report/gaps") return Response.json({ ...page([gapPosition, second], 2), stale: true });
    if (path.includes("/gap?")) {
      const ordinal = Number(new URL(path, "http://localhost").searchParams.get("ordinal"));
      inspected.push(ordinal);
      return Response.json({ id: "test-report", dataset: "B", disclosure_basis: "test-basis", ordinal, status: ordinal === 0 ? "stale" : "ready" });
    }
    if (path === "/api/openings/similar-moves") return review("ranked");
    return coverageRead(path);
  });
  try {
    await view.render();
    await settleAnalysis();
    assert.deepEqual(inspected, [0]);
    assert.equal(document.querySelector(".retained-gap-draft")?.textContent, original);
    await act(async () => {
      values.set(draftKey, JSON.stringify({ ...JSON.parse(values.get(draftKey)), pgn: newer }));
      const event = new window.Event("storage");
      Object.defineProperty(event, "key", { value: draftKey });
      window.dispatchEvent(event);
    });
    await click("Discard draft and continue");
    assert.deepEqual(inspected, [0]);
    assert.equal(JSON.parse(values.get(draftKey)).index, 0);
    assert.equal(JSON.parse(values.get(draftKey)).pgn, newer);
    assert.equal(document.querySelector(".retained-gap-draft")?.textContent, newer);
    await click("Discard draft and continue");
    await settleAnalysis();
    assert.deepEqual(inspected, [0, 1]);
    assert.equal(JSON.parse(values.get(draftKey)).index, 1);
    assert.equal(JSON.parse(values.get(draftKey)).pgn, "");
  } finally { await view.unmount(); }
});

test("scoped Coverage serializes accepted advance with a committed peer draft edit", async t => {
  const newer = "1. e4 e5 2. Bb5";
  const receipt = { command: "accepted-peer", report: "test-report", gap: 0, previous: 0 };
  const values = new Map([[draftKey, JSON.stringify({ book: "italian/white", report: "test-report", index: 0, pgn: "" })],
    [draftKey + ".saved", JSON.stringify(receipt)]]);
  let peerEdited = false;
  const peerEdit = () => {
    peerEdited = true;
    values.set(draftKey, JSON.stringify({ ...JSON.parse(values.get(draftKey)), pgn: newer }));
  };
  const view = await coverageView(values, {
    lockRequest: async (key, options, callback) => {
      if (key === draftKey + ".draft" && !peerEdited) peerEdit();
      return (callback ?? options)({});
    },
    // Without a root lock the peer edit lands after the old continuation's check,
    // while it is publishing the first of its two root draft writes.
    beforeStorageWrite: (key, value) => {
      if (!peerEdited && key === draftKey && JSON.parse(value).closedGaps?.includes(0)) peerEdit();
    },
  });
  const { document, window, click } = view;
  window.HTMLElement.prototype.scrollIntoView = () => {};
  const refresh = Promise.withResolvers();
  const second = { fen: "rnbqkbnr/pp1ppppp/8/2p5/4P3/8/PPPP1PPP/RNBQKBNR w KQkq - 0 2", moves: ["e2e4", "c7c5"], probability: .3 };
  t.mock.method(globalThis, "fetch", async path => {
    if (path === "/api/coverage/test-report/gaps") return Response.json(page([gapPosition, second], 2));
    if (path === "/api/coverage") return refresh.promise;
    if (path.includes("/gap?")) return Response.json({ id: "test-report", dataset: "B", disclosure_basis: "test-basis", ordinal: 1, status: "ready" });
    if (path === "/api/openings/similar-moves") return review("ranked");
    return coverageRead(path);
  });
  try {
    await view.render();
    await settleAnalysis();
    assert.equal(peerEdited, true);
    assert.equal(JSON.parse(values.get(draftKey)).index, 0);
    assert.equal(JSON.parse(values.get(draftKey)).pgn, newer);
    assert.equal(document.querySelector(".retained-gap-draft")?.textContent, newer);
    await click("Discard draft and continue");
    await settleAnalysis();
    assert.equal(JSON.parse(values.get(draftKey)).index, 1);
  } finally {
    refresh.resolve(Response.json({ id: "test-report" }));
    await view.unmount();
  }
});

test("scoped Coverage retains delayed typed text when a peer advances first", async t => {
  const typed = "1. e4 e5 2. Bb5";
  const values = new Map([[draftKey, JSON.stringify({ book: "italian/white", report: "test-report", index: 0, pgn: "" })]]);
  const waiting = Promise.withResolvers();
  let held = false;
  const view = await coverageView(values, {
    lockRequest: async (key, options, callback) => {
      if (key === draftKey + ".draft" && !held) { held = true; await waiting.promise; }
      return (callback ?? options)({});
    },
  });
  const { document, window, click } = view;
  window.HTMLElement.prototype.scrollIntoView = () => {};
  const second = { fen: "rnbqkbnr/pp1ppppp/8/2p5/4P3/8/PPPP1PPP/RNBQKBNR w KQkq - 0 2", moves: ["e2e4", "c7c5"], probability: .3 };
  t.mock.method(globalThis, "fetch", async path => {
    if (path === "/api/coverage/test-report/gaps") return Response.json(page([gapPosition, second], 2));
    if (path === "/api/openings/similar-moves") return review("ranked");
    return coverageRead(path);
  });
  try {
    await view.render();
    await settleAnalysis();
    await click("Paste PGN");
    const input = document.querySelector(".analysis-pgn textarea");
    await act(async () => { input.value = typed; input.dispatchEvent(new window.Event("input", { bubbles: true })); });
    await act(async () => {
      values.set(draftKey, JSON.stringify({ ...JSON.parse(values.get(draftKey)), index: 1, pgn: "" }));
      const event = new window.Event("storage");
      Object.defineProperty(event, "key", { value: draftKey });
      window.dispatchEvent(event);
      waiting.resolve();
    });
    assert.equal(JSON.parse(values.get(draftKey)).index, 1);
    assert.equal(JSON.parse(values.get(draftKey)).pgn, "");
    assert.match(document.body.textContent, /Another tab moved to a different gap/);
    assert.match(document.body.textContent, /1\. e4 e5 2\. Bb5/);
    await click("Discard retained edit");
    assert.doesNotMatch(document.body.textContent, /Another tab moved to a different gap/);
  } finally {
    waiting.resolve();
    await view.unmount();
  }
});

for (const linked of [false, true]) test(`scoped Coverage ${linked ? "linked" : "base"} settles accepted Save while WebCrypto is stalled`, async t => {
  const values = new Map([[draftKey, JSON.stringify({ book: "italian/white", report: "test-report", index: 0,
    ...(linked ? { variant: "linked", variantDataset: "B" } : {}) })]]);
  const view = await coverageView(values);
  const { document, window, click } = view;
  window.HTMLElement.prototype.scrollIntoView = () => {};
  const stalled = Promise.withResolvers();
  let hashCalls = 0;
  t.mock.method(crypto.subtle, "digest", () => { hashCalls++; return stalled.promise; });
  const refresh = Promise.withResolvers();
  const second = { fen: "rnbqkbnr/pp1ppppp/8/2p5/4P3/8/PPPP1PPP/RNBQKBNR w KQkq - 0 2", moves: ["e2e4", "c7c5"], probability: .3 };
  const inspected = [];
  const saves = [];
  const pendingKey = linked ? "tempo-lean-variant-save-v1:B" : draftKey + ".save";
  const acceptedKey = linked ? pendingKey + ".accepted" : draftKey + ".saved";
  t.mock.method(globalThis, "fetch", async (path, request) => {
    if (path === "/api/coverage/test-report/gaps") {
      const result = page([gapPosition, second], 2);
      return Response.json({ ...result, scan: { ...result.scan, ...(linked ? { variant: "linked" } : {}) } });
    }
    if (linked && path === "/api/coverage/variants/italian/white?dataset=B") return Response.json({ dataset: "B", variants: [{ id: "linked", name: "Linked repertoire" }] });
    if (path === "/api/openings/similar-moves") return review("ranked");
    if (path === "/api/coverage/preview") return Response.json({ command: "accepted", responses: [], conflicts: [], new_replies: 1 });
    if (path === "/api/coverage/variants/preview") {
      const draft = JSON.parse(request.body);
      return Response.json({ command: "accepted", address: draft.address, dataset: "B", draft: "digest", destination: "variant" });
    }
    if (path === "/api/coverage/save" || path === "/api/coverage/variants/save") {
      const command = JSON.parse(request.body);
      saves.push(command);
      return Response.json(linked ? { command: "accepted", address: command.draft.address, dataset: "B", draft: "digest", destination: "variant" }
        : { command: "accepted", lines: ["accepted-line"] });
    }
    if (path === "/api/coverage") return refresh.promise;
    if (path.includes("/gap?")) {
      const ordinal = Number(new URL(path, "http://localhost").searchParams.get("ordinal"));
      inspected.push(ordinal);
      return Response.json({ id: "test-report", dataset: "B", disclosure_basis: "test-basis", ordinal, status: "ready" });
    }
    return coverageRead(path);
  });
  try {
    await view.render();
    await settleAnalysis();
    await click("Show all legal moves");
    await act(async () => document.querySelector('.analysis-move-row[data-san="Nf3"]').click());
    await click("Confirm Nf3 and next");
    await settleAnalysis();
    assert.equal(saves.length, 1);
    assert.equal(values.has(pendingKey), false, "a stalled optional fingerprint must not hold the accepted command");
    assert.equal(JSON.parse(values.get(acceptedKey)).command, "accepted");
    const digest = linked ? JSON.parse(values.get(acceptedKey + ".draft")).digest : JSON.parse(values.get(acceptedKey)).draftDigest;
    assert.match(digest, /^[0-9a-f]{64}$/);
    assert.equal(hashCalls, 0);
    assert.equal(JSON.parse(values.get(draftKey)).index, 1);
    assert.deepEqual(inspected, [1]);
  } finally {
    await view.unmount();
    refresh.resolve(Response.json({ id: "test-report" }));
  }
});

for (const prior of ["withheld", "unavailable", "hydrating"]) test(`scoped Coverage protects an addressed draft from foreground scan while prior report is ${prior}`, async t => {
  const pgn = "1. e4 e5 2. Nf3";
  const draft = { book: "italian/white", report: "test-report", index: 0, pgn };
  const values = new Map([[draftKey, JSON.stringify(draft)]]);
  let holdDiscard = false;
  const discardGate = Promise.withResolvers();
  const view = await coverageView(values, { lockRequest: async (key, options, callback) => {
    if (key === draftKey + ".draft" && holdDiscard) { holdDiscard = false; await discardGate.promise; }
    return (callback ?? options)({});
  } });
  const { document, window, click, button } = view;
  window.HTMLElement.prototype.scrollIntoView = () => {};
  const hydrating = Promise.withResolvers();
  let recover = false;
  const scans = [];
  const withheld = { id: "test-report", dataset: "B", withheld: true, disclosure_basis: "concealed" };
  t.mock.method(globalThis, "fetch", async (path, request) => {
    if (path === "/api/coverage/test-report/gaps") {
      if (recover) return Response.json({ ...page([gapPosition], 1), stale: true });
      if (prior === "withheld") return Response.json(withheld);
      if (prior === "hydrating") return hydrating.promise;
      return Response.json({ code: "view_unavailable", error: "Coverage unavailable" }, { status: 503 });
    }
    if (path.includes("/gap?")) return Response.json({ id: "test-report", dataset: "B", disclosure_basis: "test-basis", ordinal: 0, status: "ready" });
    if (path === "/api/coverage/new-report/gaps") return Response.json({ ...page([], 0), id: "new-report" });
    if (path === "/api/coverage/new-report/studied") return Response.json({ id: "new-report", studied: 0 });
    if (path === "/api/coverage") {
      scans.push(JSON.parse(request.body));
      return Response.json({ id: "new-report" });
    }
    if (path === "/api/openings/similar-moves") return review("ranked");
    return coverageRead(path);
  });
  const waitFor = async predicate => {
    for (let i = 0; i < 100; i++) {
      if (predicate()) return;
      await act(async () => new Promise(resolve => setTimeout(resolve, 20)));
    }
    assert.fail(document.body.textContent);
  };
  try {
    await view.render();
    await waitFor(() => Boolean(button("Discard unavailable gap draft")));
    assert.equal(button("Scan repertoire")?.disabled, true);
    assert.doesNotMatch(document.body.textContent, /1\. e4 e5 2\. Nf3/);
    await act(async () => button("Scan repertoire").click());
    assert.equal(scans.length, 0);
    assert.equal(JSON.parse(values.get(draftKey)).pgn, pgn);
    if (prior === "unavailable") {
      await waitFor(() => Boolean(button("Reload gaps")));
      recover = true;
      await click("Reload gaps");
      await waitFor(() => Boolean(document.querySelector(".analysis-pgn textarea")));
      assert.equal(document.querySelector(".analysis-pgn textarea").value || document.querySelector(".analysis-pgn textarea").defaultValue, pgn);
      assert.equal(button("Scan repertoire")?.disabled, true);
      assert.equal(button("Retry scan")?.disabled, true);
      const input = document.querySelector(".analysis-pgn textarea");
      await act(async () => { input.value = ""; input.dispatchEvent(new window.Event("input", { bubbles: true })); });
      await click("Back to list");
    } else {
      if (prior === "withheld") {
        holdDiscard = true;
        await click("Discard unavailable gap draft");
        const newer = "1. e4 e5 2. Bb5";
        await act(async () => {
          values.set(draftKey, JSON.stringify({ ...draft, pgn: newer }));
          const event = new window.Event("storage");
          Object.defineProperty(event, "key", { value: draftKey });
          window.dispatchEvent(event);
          discardGate.resolve();
        });
        assert.equal(JSON.parse(values.get(draftKey)).pgn, newer);
        assert.doesNotMatch(document.body.textContent, /Bb5/);
        assert.equal(button("Scan repertoire")?.disabled, true);
      }
      await click("Discard unavailable gap draft");
      assert.equal(JSON.parse(values.get(draftKey)).pgn, "");
      assert.equal(document.querySelector(".retained-gap-draft"), null);
    }
    await click("Scan repertoire");
    await waitFor(() => JSON.parse(values.get(draftKey)).report === "new-report");
    assert.equal(scans.length, 1);
    assert.equal(JSON.parse(values.get(draftKey)).pgn, "");
  } finally {
    discardGate.resolve();
    hydrating.resolve(Response.json(withheld));
    await view.unmount();
  }
});

for (const mode of ["active", "stale", "accepted", "legacy settled"]) test(`scoped Coverage protects replacement choices without pasted PGN (${mode})`, async t => {
  const replacements = { "private-choice": "g1f3" };
  const draft = { book: "italian/white", report: "test-report", index: 0, pgn: "", replacements,
    ...(mode === "legacy settled" ? { savedReport: "test-report" } : {}) };
  const values = new Map([[draftKey, JSON.stringify(draft)]]);
  if (mode === "accepted") values.set(draftKey + ".saved", JSON.stringify({ command: "accepted-old", report: "test-report", gap: 0, previous: 0 }));
  const view = await coverageView(values);
  const { document, window, click, button } = view;
  window.HTMLElement.prototype.scrollIntoView = () => {};
  const second = { fen: "rnbqkbnr/pp1ppppp/8/2p5/4P3/8/PPPP1PPP/RNBQKBNR w KQkq - 0 2", moves: ["e2e4", "c7c5"], probability: .3 };
  const refresh = Promise.withResolvers();
  const inspected = [];
  let scans = 0;
  t.mock.method(globalThis, "fetch", async path => {
    if (path === "/api/coverage/test-report/gaps") return Response.json({ ...page([gapPosition, second], 2), stale: mode === "stale" });
    if (path === "/api/coverage/new-report/gaps") return Response.json({ ...page([], 0), id: "new-report" });
    if (path === "/api/coverage/new-report/studied") return Response.json({ id: "new-report", studied: 0 });
    if (path === "/api/coverage") {
      scans++;
      return mode === "accepted" ? refresh.promise : Response.json({ id: "new-report" });
    }
    if (path.includes("/gap?")) {
      const ordinal = Number(new URL(path, "http://localhost").searchParams.get("ordinal"));
      inspected.push(ordinal);
      return Response.json({ id: "test-report", dataset: "B", disclosure_basis: "test-basis", ordinal,
        status: mode === "stale" && ordinal === 0 ? "stale" : "ready" });
    }
    if (path === "/api/openings/similar-moves") return review("ranked");
    return coverageRead(path);
  });
  try {
    await view.render();
    await settleAnalysis();
    assert.deepEqual(JSON.parse(values.get(draftKey)).replacements, replacements);
    assert.equal(button("Scan repertoire")?.disabled, true);
    if (mode !== "legacy settled") {
      assert.equal(button("Skip")?.disabled, true);
      assert.equal(button("Back to list")?.disabled, true);
    }
    assert.equal(scans, 0);
    if (mode === "active") {
      await click("Clear staged repertoire changes");
      assert.deepEqual(JSON.parse(values.get(draftKey)).replacements, {});
      await click("Back to list");
      await click("Scan repertoire");
      assert.equal(scans, 1);
    } else if (mode === "legacy settled") {
      await click("Discard unavailable gap draft");
      assert.deepEqual(JSON.parse(values.get(draftKey)).replacements, {});
      assert.equal(JSON.parse(values.get(draftKey)).savedReport, "test-report");
      await click("Scan repertoire");
      assert.equal(scans, 1);
    } else {
      assert.match(document.body.textContent, /Staged repertoire changes are retained/);
      assert.doesNotMatch(document.body.textContent, /private-choice|g1f3/);
      await click("Discard draft and continue");
      await settleAnalysis();
      assert.equal(JSON.parse(values.get(draftKey)).index, 1);
      assert.deepEqual(JSON.parse(values.get(draftKey)).replacements, {});
    }
  } finally {
    refresh.resolve(Response.json({ id: "test-report" }));
    await view.unmount();
  }
});

for (const [action, race] of [["correction", true], ["remove choice", true], ["Confirm", true], ["clear choices", true], ["own lead-in", true], ["correction", false], ["remove choice", false]]) test(`scoped Coverage ${race ? "rejects stale" : "applies current"} ${action} under draft lock`, async t => {
  const pgn = action === "Confirm" ? "" : "1. e4 e5 2. Nc3";
  const choices = ["remove choice", "clear choices", "own lead-in"].includes(action) ? { old: "b1c3" } : {};
  const draft = { book: "italian/white", report: "test-report", index: 0, pgn, replacements: choices,
    ...(action === "own lead-in" ? { stagedReply: { report: "test-report", gap: 0 } } : {}) };
  const peerDraft = { ...draft, pgn: "1. e4 e5 2. Bb5", replacements: { peer: "f1b5" } };
  const values = new Map([[draftKey, JSON.stringify(draft)]]);
  let armed = false;
  let peerEdited = false;
  const view = await coverageView(values, { lockRequest: async (key, options, callback) => {
    if (key === draftKey + ".draft" && armed) {
      armed = false;
      peerEdited = true;
      values.set(draftKey, JSON.stringify(peerDraft));
    }
    return (callback ?? options)({});
  } });
  const { document, window, click } = view;
  window.HTMLElement.prototype.scrollIntoView = () => {};
  const previews = [];
  const corrections = [];
  const saves = [];
  t.mock.method(globalThis, "fetch", async (path, request) => {
    if (path === "/api/coverage/test-report/gaps") return Response.json(page([gapPosition], 1));
    if (path === "/api/openings/similar-moves") return review("ranked");
    if (path === "/api/coverage/preview") {
      previews.push(JSON.parse(request.body));
      return Response.json({ command: "preview", new_replies: 1, responses: [],
        conflicts: action === "correction" ? [{ position: "conflict", number: 2, turn: "white", saved: { reply: "Nf3", movement: "g1f3", line: "1. e4 e5 2. Nf3" },
          proposed: [{ reply: "Nc3", movement: "b1c3", line: pgn }] }] : [],
        staged: action === "remove choice" ? [{ position: "old", old: "Nf3", new: "Nc3", valid: true }] : [] });
    }
    if (path === "/api/coverage/correct") {
      corrections.push(JSON.parse(request.body));
      return Response.json({ pgn: "1. e4 e5 2. Nc3", trims: [] });
    }
    if (path === "/api/coverage/save") {
      saves.push(JSON.parse(request.body));
      return Response.json({ command: "preview", lines: ["would-save"] });
    }
    return coverageRead(path);
  });
  try {
    await view.render();
    await settleAnalysis();
    if (action === "correction" || action === "remove choice") await click("Preview");
    if (action === "Confirm") {
      await click("Show all legal moves");
      await act(async () => document.querySelector('.analysis-move-row[data-san="Nf3"]').click());
    }
    const previewCount = previews.length;
    armed = race;
    const button = { correction: "Use new reply in both · Nc3", "remove choice": "Remove change", Confirm: "Confirm Nf3 and next",
      "clear choices": "Clear staged repertoire changes", "own lead-in": "Use pasted line’s own lead-in" }[action];
    await click(button);
    assert.equal(peerEdited, race);
    if (race) {
      assert.deepEqual(JSON.parse(values.get(draftKey)), peerDraft);
      assert.match(document.body.textContent, /The draft changed\. Review the current draft/);
      assert.equal(previews.length, previewCount, "a rejected stale mutation cannot preview a derived draft");
    } else {
      const expectedChoices = action === "correction" ? { conflict: "b1c3" } : {};
      assert.deepEqual(JSON.parse(values.get(draftKey)).replacements, expectedChoices);
      assert.equal(previews.length, previewCount + 1);
      assert.deepEqual(previews.at(-1).replacements, expectedChoices);
      assert.doesNotMatch(document.body.textContent, /The draft changed/);
    }
    assert.equal(corrections.length, action === "correction" ? 1 : 0);
    assert.equal(saves.length, 0);
  } finally { await view.unmount(); }
});

test("scoped Coverage accepts successive queued direct text edits", async t => {
  const values = new Map([[draftKey, JSON.stringify({ book: "italian/white", report: "test-report", index: 0, pgn: "" })]]);
  let queue = Promise.resolve();
  const view = await coverageView(values, { lockRequest: (key, options, callback) => {
    const action = callback ?? options;
    if (key !== draftKey + ".draft") return Promise.resolve(action({}));
    const result = queue.then(() => action({}));
    queue = result.catch(() => {});
    return result;
  } });
  const { window, document, click } = view;
  window.HTMLElement.prototype.scrollIntoView = () => {};
  t.mock.method(globalThis, "fetch", async path => {
    if (path === "/api/coverage/test-report/gaps") return Response.json(page([gapPosition], 1));
    if (path === "/api/openings/similar-moves") return review("ranked");
    return coverageRead(path);
  });
  try {
    await view.render();
    await click("Paste PGN");
    const input = document.querySelector(".analysis-pgn textarea");
    await act(async () => {
      input.value = "1. e4 e5 2. Nf3";
      input.dispatchEvent(new window.Event("input", { bubbles: true }));
      input.value = "1. e4 e5 2. Nf3 Nc6";
      input.dispatchEvent(new window.Event("input", { bubbles: true }));
      await queue;
    });
    assert.equal(JSON.parse(values.get(draftKey)).pgn, "1. e4 e5 2. Nf3 Nc6");
    assert.doesNotMatch(document.body.textContent, /The draft changed/);
  } finally { await view.unmount(); }
});
