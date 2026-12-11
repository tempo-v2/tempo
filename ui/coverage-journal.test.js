import assert from "node:assert/strict";
import { createRequire } from "node:module";
import { test } from "node:test";
import { fileURLToPath } from "node:url";
import { build } from "esbuild";
import { parseHTML } from "linkedom";
import { act, createElement } from "react";
import { createRoot } from "react-dom/client";

test("mounted Coverage parks predecessor work and retries it only in its confirmed dataset", async t => {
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
  const journal = "tempo-lean-gap-draft-v1";
  const pending = { report: "old-report", command: "old-order" };
  const predecessor = JSON.stringify(pending);
  const values = new Map([[journal + ".apply", predecessor]]);
  const draft = JSON.stringify({ book: "italian/white", line: "1. e4", through: 8, report: "b-report", index: 30 });
  values.set(journal + ":B", draft);
  Object.defineProperty(globalThis, "localStorage", { configurable: true, value: {
    getItem: key => values.get(key) ?? null,
    setItem: (key, value) => values.set(key, value),
    removeItem: key => values.delete(key),
  } });
  Object.defineProperty(globalThis, "navigator", { configurable: true, value: {
    locks: { request: async (_, options, callback) => (callback ?? options)({}) },
  } });
  const root = createRoot(document.querySelector("main"));
  let dataset = "B";
  const mutations = [];
  const scans = [];
  let heldProof = null;
  let reportUnavailable = false;
  let oldReportWithheld = false;
  let boardReportWithheld = false;
  let heldScanReport;
  let heldVariantSave;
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
    if (path === "/api/coverage/b-linked/gaps") {
      const result = report("b-linked");
      return Response.json({ ...result, total: 1, gaps: [gap], variant_name: "Linked repertoire",
        scan: { ...result.scan, variant: "linked" } });
    }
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
      return Response.json({ id: heldScanReport ? "b-scanned" : wrongScanReport ? "new-report" : "b-report" });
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
  const lichess = () => [...document.querySelectorAll("a")].find(link => link.textContent.trim() === "Open line in Lichess");
  const visible = visible => act(async () => {
    hidden = !visible;
    document.dispatchEvent(new window.Event("visibilitychange"));
  });
  const button = title => [...document.querySelectorAll("button")].find(row => row.textContent.trim() === title);
  const click = title => act(async () => {
    assert.equal(button(title)?.disabled, false, title + ": " + document.body.textContent);
    button(title).click();
  });
  try {
    await act(async () => root.render(createElement(Notifications, null, createElement(Gaps))));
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
    assert.equal(document.querySelector("textarea")?.value, "1. e4 c5 2. c3");

    let releaseBoardPage;
    heldBoardPage = new Promise(resolve => { releaseBoardPage = resolve; });
    await act(async () => {
      hidden = true;
      document.dispatchEvent(new window.Event("visibilitychange"));
      hidden = false;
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
      hidden = true;
      document.dispatchEvent(new window.Event("visibilitychange"));
      dataset = next;
      hidden = false;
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
    const renderBoardStart = (dataset, view = dataset) => act(async () => {
      root.render(createElement(Notifications, null, createElement(Gaps, {
        key: "board-start-" + view,
        start: { dataset, book: { id: "italian", color: "white" }, route },
      })));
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
    assert.equal(button("Scan from board position").disabled, true, "the exact receipt for an older draft cannot clear newer text");
    await click("Preview");
    assert.equal(variantPreviewReads.at(-1)?.pgn, thirdVariantInput);
    await click("Save to Linked repertoire");
    assert.equal(variantSaveWrites.at(-1)?.draft.pgn, thirdVariantInput);
    assert.equal(button("Scan from board position").disabled, false, "the exact receipt clears the unchanged saved draft");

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

    const retainedVariantInput = "1. e4 e5 2. Bb5";
    await act(async () => enterVariant(retainedVariantInput));
    assert.equal(button("Scan from board position").disabled, true);
    boardReportWithheld = false;
    await publishDraft(JSON.stringify({ book: "italian/white", report: "b-report", index: 0, through: 8 }));
    const otherReportScans = scans.length;
    await click("Scan from board position");
    assert.equal(scans.length, otherReportScans + 1, "another report's scan stays independent of the retained variant text");
    await publishDraft(linkedDraft);
    assert.equal(button("Scan from board position").disabled, true);
    await click("Preview");
    assert.equal(variantPreviewReads.at(-1)?.pgn, retainedVariantInput, "the other report cannot clear the original draft");

    await act(async () => root.render(createElement(Notifications, null, createElement(Gaps, { key: "override-draft" }))));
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
    await act(async () => root.unmount());
    for (const key of ["document", "window", "localStorage", "navigator", "IS_REACT_ACT_ENVIRONMENT", ...Object.keys(boardGlobals)]) {
      if (previous[key]) Object.defineProperty(globalThis, key, previous[key]);
      else delete globalThis[key];
    }
  }
});
