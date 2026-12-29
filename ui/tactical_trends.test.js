import { test } from "node:test";
import assert from "node:assert/strict";
import { createRequire } from "node:module";
import { fileURLToPath } from "node:url";
import { build } from "esbuild";
import { parseHTML } from "linkedom";
import { act, createElement } from "react";
import { createRoot } from "react-dom/client";
import { compareMetric, dashboardRows, decodeImpact, decodeTrends, practiceSet, shuffledAddresses, summarize } from "./src/tactical_trends.js";

const reply = { dataset: "profile", revision: 8, start: "2026-03-08", end: "2026-03-15",
  earliest: "2026-03-02", pending: 1, undated: 3, coverage: [
    { day: "2026-03-07", complete: 1, games: 1 },
    { day: "2026-03-08", complete: 0, games: 1 },
    { day: "2026-03-15", complete: 1, games: 1 },
  ], days: [
    { day: "2026-03-02", motif: "Mate", found: 1, missed: 0, equivalent: 0 },
    { day: "2026-03-08", motif: "Fork", found: 1, missed: 1, equivalent: 0 },
    { day: "2026-03-09", motif: "Fork", found: 0, missed: 3, equivalent: 0 },
    { day: "2026-03-15", motif: "Mate", found: 1, missed: 0, equivalent: 0 },
    { day: "2026-03-15", motif: "Pin", found: 0, missed: 0, equivalent: 8 },
  ] };

test("Tactical trends use weighted counts, history before the first point and calendar days across DST", () => {
  const rows = summarize(decodeTrends(reply, "profile"), 7);
  const all = rows[0];
  assert.equal(all.points.length, 8);
  assert.equal(all.points[0].start, "2026-03-02");
  assert.equal(all.points[0].accuracy, 100 * 2 / 3);
  assert.equal(all.points.at(-2).partial, true);
  assert.equal(all.points.at(-1).accuracy, 25);
  assert.equal(all.points.at(-1).partial, false);
  assert.equal(all.delta, 25 - 100 * 2 / 3);
  assert.equal(all.partialComparison, true);
  assert.equal(all.period.games, 2);
  assert.equal(all.period.opportunities, 14);
  assert.equal(all.period.accuracy, 100 * 2 / 6);
  assert.equal(rows.find(row => row.motif === "Fork").period.accuracy, 20);
  const pin = rows.find(row => row.motif === "Pin");
  assert.equal(pin.period.accuracy, null);
  assert.equal(pin.delta, null);
  assert.equal(pin.period.opportunities, 8);
  assert.equal(rows.find(row => row.motif === "Mate").points[1].accuracy, null);
});

test("Tactical trend windows agree with an independent direct calculation on sparse days", () => {
  const days = Array.from({ length: 200 }, (_, index) => ({
    day: new Date(Date.UTC(2025, 8, 1 + index * 3)).toISOString().slice(0, 10),
    motif: index % 3 === 0 ? "Fork" : "Pin", found: index % 5, missed: index % 9, equivalent: 1,
  }));
  for (const span of [1, 30, 90, 365]) {
    const start = new Date(Date.parse(reply.end) - (span - 1) * 86400000).toISOString().slice(0, 10);
    for (const width of [7, 30, 90]) {
      const [all] = summarize({ ...reply, days, start }, width);
      assert.equal(all.points.length, span);
      for (const point of all.points) {
        const rows = days.filter(row => row.day >= point.start && row.day <= point.end);
        assert.equal(point.found, rows.reduce((n, row) => n + row.found, 0));
        assert.equal(point.missed, rows.reduce((n, row) => n + row.missed, 0));
        assert.equal(point.equivalent, rows.length);
      }
    }
  }
});

test("Incomplete and stale trend results cannot masquerade as zero accuracy", () => {
  for (const change of [{ dataset: "other" }, { start: "2026-02-29" }, { coverage: null },
    { days: [{ ...reply.days[0], found: -1 }] }, { start: "2001-01-01" }]) {
    assert.throws(() => decodeTrends({ ...reply, ...change }, "profile"), /incomplete/);
  }
  assert.equal(summarize({ ...reply, days: [] }, 30)[0].period.accuracy, null);
});

test("All history accepts 1,095 visible days and the preceding 179 days only", () => {
  const page = { ...reply, start: "2023-12-29", end: "2026-12-27", earliest: "2000-01-01",
    days: [{ ...reply.days[0], day: "2023-07-03" }] };
  assert.equal(decodeTrends(page, "profile"), page);
  assert.throws(() => decodeTrends({ ...page, start: "2023-12-28" }, "profile"), /incomplete/);
  assert.throws(() => decodeTrends({ ...page, days: [{ ...page.days[0], day: "2023-07-02" }] }, "profile"), /incomplete/);
});

test("Overlay ranks unrounded percentage point gaps, breaks ties by sample and keeps unknown comparisons last", () => {
  const rows = dashboardRows(reply, false);
  const [total] = rows;
  assert.equal(total.gap, 25 - 100 * 3 / 7);
  assert.equal(total.windows[7].points.length, total.windows[30].points.length);
  const ranked = rows.slice(1).sort(compareMetric(row => row.gap, false));
  assert.deepEqual(ranked.map(row => row.motif), ["Fork", "Mate", "Pin"]);
  assert.equal(ranked[0].gap, -20);
  assert.equal(ranked[2].gap, null);
  const sample = (motif, gap, found) => ({ motif, gap, recent: { found, missed: 0 } });
  const ties = [sample("Same", 0, 2), sample("Bigger", 0, 10), sample("First", 0, 2),
    sample("Unknown", null, 0), sample("Small", -0.01, 1)];
  assert.deepEqual([...ties].sort(compareMetric(row => row.gap, false)).map(row => row.motif),
    ["Small", "Bigger", "First", "Same", "Unknown"]);
  const descending = compareMetric(row => row.gap, true);
  assert.deepEqual([...ties].sort((a, b) => -descending(a, b)).map(row => row.motif),
    ["Bigger", "First", "Same", "Small", "Unknown"]);
});

function candidate(id, motif, swing, result = "loss") {
  return { dataset: reply.dataset, puzzle: "p" + id, revision: "version", game: "g" + id, ply: 2,
    motif, played_day: reply.end, swing, major: swing >= 20, result };
}

test("Mixed practice balances severe misses, unscored non-wins and diversity without leaking ranking into Start", () => {
  const pool = [
    ...Array.from({ length: 36 }, (_, i) => candidate(i, ["Fork", "Pin", "Skewer"][i % 3], 90 - i)),
    candidate(36, "Mate", null, "win"), candidate(37, "Mate", null, "draw"), candidate(38, "Mate", null),
    candidate(39, "Mate", null), candidate(40, "Mate", null),
    { ...candidate(41, "Mate", 85), game: "g0" }, { ...candidate(42, "Mate", 86), puzzle: "p1" },
  ];
  const first = practiceSet(pool, "", []);
  assert.deepEqual(first.map(c => c.puzzle), ["p0", "p1", "p2", "p3", "p4", "p5", "p6", "p7", "p38", "p39"]);
  const second = practiceSet(pool, "", first.map(c => c.puzzle));
  assert.equal(second.length, 10);
  assert.ok(second.every(row => !first.some(used => used.puzzle === row.puzzle)));
  assert.equal(new Set(second.map(row => row.game)).size, 10);
  assert.ok(["Fork", "Pin", "Mate", "Skewer"].every(m => second.filter(row => row.motif === m).length <= 3));
  assert.deepEqual(practiceSet(pool.slice(0, 2), "", ["p0"]).map(c => c.puzzle), ["p1", "p0"]);
  assert.equal(practiceSet(pool, "Fork", []).length, 10);
  assert.equal(practiceSet(pool.filter(c => c.motif === "Fork"), "", []).length, 3);
  const start = shuffledAddresses(first);
  assert.deepEqual(new Set(start.map(s => s.puzzle)), new Set(first.map(s => s.puzzle)));
  assert.ok(start.every(s => !("swing" in s) && !("result" in s)));
});

test("Unscored places survive a full family of stronger swings when eight majors still fit", () => {
  const majors = ["Fork", "Fork", "Fork", "Pin", "Pin", "Pin", "Skewer", "Skewer", "Skewer", "Mate", "Mate"]
    .map((motif, index) => candidate(index, motif, 90 - index));
  const pool = [...majors, candidate(11, "Fork", null), candidate(12, "Fork", null)];
  const mixed = practiceSet(pool, "", []);
  assert.deepEqual(mixed.map(row => row.puzzle), ["p0", "p3", "p4", "p5", "p6", "p7", "p8", "p9", "p11", "p12"]);
  // When more than one reserve pair fits, preserve the strongest major moves.
  const alternatives = [...pool, candidate(13, "Mate", null, "draw"), candidate(14, "Mate", null, "draw")];
  assert.deepEqual(practiceSet(alternatives, "", []).map(row => row.puzzle),
    ["p0", "p1", "p2", "p3", "p4", "p5", "p6", "p7", "p13", "p14"]);
  assert.ok(practiceSet(pool, "", ["p11", "p12"]).every(row => row.major));
});

test("A full mix can displace the highest swing to free a shared game or puzzle", () => {
  for (const conflict of ["game", "puzzle"]) {
    const pool = [
      ...Array.from({ length: 4 }, (_, i) => candidate(i + 1, "Fork", 99 - i)),
      { ...candidate("Pin", "Pin", 93), [conflict]: conflict === "game" ? "g1" : "p1" },
      ...Array.from({ length: 3 }, (_, i) => candidate(i + 5, "Skewer", 90 - i)),
      candidate(8, "Mate", 50), candidate(9, "Hanging piece", null), candidate(10, "Winning exchange", null),
    ];
    const mixed = practiceSet(pool, "", []);
    assert.deepEqual(mixed.map(row => row.motif), [
      "Fork", "Fork", "Fork", "Pin", "Skewer", "Skewer", "Skewer", "Mate", "Winning exchange", "Hanging piece",
    ]);
    assert.deepEqual(mixed.slice(0, 3).map(row => row.puzzle), ["p2", "p3", "p4"]);
    assert.equal(new Set(mixed.map(row => row.game)).size, 10);
    assert.equal(new Set(mixed.map(row => row.puzzle)).size, 10);
    assert.equal(mixed.filter(row => row.major).length, 8);
  }
});

test("Dense recommendations keep both pending losses even at the end of a 360-candidate pool", () => {
  const pool = Array.from({ length: 360 }, (_, i) =>
    candidate(i, i < 38 || i >= 358 ? "Fork" : "family-" + i % 8, i >= 358 ? null : 95 - i / 10));
  const mixed = practiceSet(pool, "", []);
  assert.equal(mixed.length, 10);
  assert.equal(mixed.filter(row => row.major).length, 8);
  assert.equal(mixed.filter(row => row.motif === "Fork").length, 3);
  assert.deepEqual(new Set(mixed.map(row => row.puzzle)),
    new Set(["p0", "p38", "p39", "p40", "p41", "p42", "p43", "p44", "p358", "p359"]));
  const next = practiceSet(pool, "", mixed.map(row => row.puzzle));
  assert.equal(next.length, 10);
  assert.ok(next.every(row => !mixed.some(prior => prior.puzzle === row.puzzle)));
});

const stats = { scored: 0, major: 0, wins: 0, draws: 0, losses: 0, unknown: 0, average_swing: null };
const scored = { ...stats, scored: 2, major: 1, losses: 1, average_swing: 30 };
const impact = { dataset: reply.dataset, revision: reply.revision, start: "2026-02-14", end: reply.end,
  games: 3, complete: 2, rows: [
    { motif: "", found: 3, missed: 4, equivalent: 8, ...scored },
    { motif: "Fork", found: 1, missed: 4, equivalent: 0, ...scored },
    { motif: "Mate", found: 2, missed: 0, equivalent: 0, ...stats },
    { motif: "Pin", found: 0, missed: 0, equivalent: 8, ...stats },
  ], candidates: [candidate(1, "Fork", 60), candidate(2, "Fork", null)] };

test("Stale or malformed impact data cannot authorize practice or imply zero impact", () => {
  assert.equal(decodeImpact(impact, reply), impact);
  for (const patch of [{ dataset: "other" }, { revision: 1 }, { start: reply.end }, { end: reply.start },
    { rows: [] }, { rows: [{ ...impact.rows[0], scored: 0 }] }, { rows: [{ ...impact.rows[0], draws: 1 }] },
    { candidates: [{ ...impact.candidates[0], dataset: "other" }] }, { candidates: [candidate(3, "Fork", -20)] },
    { candidates: [candidate(3, "Unknown", null)] }]) {
    assert.throws(() => decodeImpact({ ...impact, ...patch }, reply), /incomplete/);
  }
});

async function dashboardHarness(t) {
  const { outputFiles: [bundle] } = await build({
    absWorkingDir: fileURLToPath(new URL(".", import.meta.url)), entryPoints: ["src/tactical_trends.jsx"],
    bundle: true, platform: "node", format: "cjs", external: ["react"], write: false,
  });
  const module = { exports: {} };
  new Function("require", "module", "exports", bundle.text)(createRequire(import.meta.url), module, module.exports);
  const { document, window } = parseHTML("<html><body><main></main></body></html>");
  Object.assign(globalThis, { document, window, IS_REACT_ACT_ENVIRONMENT: true });
  const root = createRoot(document.querySelector("main"));
  t.after(async () => {
    await act(async () => root.unmount());
    delete globalThis.document;
    delete globalThis.window;
    delete globalThis.IS_REACT_ACT_ENVIRONMENT;
  });
  t.mock.timers.enable({ apis: ["setTimeout"] });
  const click = async text => {
    const button = [...document.querySelectorAll("button")].find(node => node.textContent === text);
    assert.ok(button, text);
    await act(async () => button.click());
  };
  const fire = async () => act(async () => t.mock.timers.tick(15000));
  return { document, window, click, fire, render: props =>
    act(async () => root.render(createElement(module.exports.TacticalTrends, props))) };
}

test("Mounted dashboard offers both windows and graded practice while impact failures leave accuracy usable", async t => {
  const { document, window, click, fire, render } = await dashboardHarness(t);
  const calls = [], starts = [];
  let mode = "ok", held;
  const trendsURL = "/api/games/tactical-trends?dataset=profile&range=90";
  const impactURL = "/api/games/tactical-impact?dataset=profile&revision=8&end=2026-03-15";
  t.mock.method(globalThis, "fetch", async (path, { signal }) => {
    calls.push(path);
    if (path === trendsURL) return Response.json(reply);
    if (path === impactURL) {
      if (mode === "down") return Response.json({ error: "Offline" }, { status: 502 });
      if (mode === "hold") {
        held = signal;
        await new Promise(resolve => signal.addEventListener("abort", resolve));
      }
      return Response.json(impact);
    }
    return Response.json({}, { status: 404 });
  });
  await render({ dataset: reply.dataset, onPracticeSet: set => starts.push(set) });
  assert.deepEqual(calls, [trendsURL, impactURL]);
  assert.equal(document.querySelectorAll(".trend-plot .trend-line").length, 2);
  assert.equal(document.querySelectorAll(".trend-mini .trend-line").length, 6);
  assert.deepEqual([...document.querySelectorAll('th[scope="row"] button')].map(b => b.textContent), ["Fork", "Mate", "Pin"]);
  assert.match(document.querySelector(".trend-summary").textContent, /25.0%.*42.9%.*-17.9 pp/);
  const readouts = () => [...document.querySelectorAll(".trend-readout > div")].map(node => node.textContent);
  const sampleLabels = selector => [...document.querySelectorAll(selector)].map(node => node.textContent);
  assert.deepEqual(sampleLabels(".trend-summary small"), ["Small sample", "Small sample"]);
  assert.deepEqual(sampleLabels("tbody tr:first-child small").slice(0, 2), ["3 scored · Small sample", "5 scored · Small sample"]);
  assert.ok(readouts().every(text => text.includes("Small sample")));
  const slider = document.querySelector("input");
  await act(async () => {
    slider.value = "0";
    slider.dispatchEvent(new window.Event("input", { bubbles: true }));
  });
  assert.match(document.querySelector(".trend-readout").textContent, /7 days · 66.7%.*2026-03-08.*30 days · 66.7%/);
  assert.ok(readouts().every(text => text.includes("Small sample")), "both historical windows are sparse");
  await click("Pin");
  assert.ok(readouts().every(text => text.includes("No scored opportunities") && !text.includes("Small sample")));
  assert.deepEqual(sampleLabels(".trend-summary small"), ["No scored opportunities", "No scored opportunities"]);
  await click("Fork");
  await click("90d");
  assert.match(readouts()[0], /Small sample/);
  assert.equal(document.querySelectorAll(".trend-plot .trend-line").length, 1);
  await click("7d + 30d");
  await click("Impact");
  assert.match(document.querySelector('[aria-label="Impact by motif"]').textContent, /33.3.*0–0–1.*30.0 pp.*2 \/ 4/);
  assert.equal(starts.length, 0);
  await click("Practise this motif");
  assert.equal(starts[0].length, 2);
  await click("Accuracy");
  assert.equal(calls.length, 2, "filter, sort, windows and handoff remain local");
  await click("Major / 100 ↕");
  mode = "down";
  await fire();
  assert.match(document.body.textContent, /Impact unavailable/);
  assert.equal(document.querySelector(".trend-practice"), null);
  assert.equal(document.querySelectorAll(".trend-plot .trend-line").length, 2);
  mode = "hold";
  await click("Retry impact");
  assert.equal(held.aborted, false);
  await act(async () => {
    document.hidden = true;
    document.dispatchEvent(new window.Event("visibilitychange"));
  });
  assert.equal(held.aborted, true);
  await fire();
  assert.deepEqual(calls, [trendsURL, impactURL, trendsURL, impactURL, impactURL]);
});

test("Accuracy refresh failure and retry preserve independent impact until the basis changes", async t => {
  const { document, click, fire, render } = await dashboardHarness(t);
  const launches = [], reports = [];
  let accuracy = "ok", revision = 8, releaseRetry, changed = 0;
  t.mock.method(globalThis, "fetch", async path => {
    const { pathname, searchParams } = new URL(path, "http://tempo.test");
    if (pathname === "/api/games/tactical-trends") {
      if (accuracy === "down") return Response.json({ error: "Accuracy offline" }, { status: 502 });
      if (accuracy === "hold") await new Promise(resolve => { releaseRetry = resolve; });
      if (accuracy === "profile") return Response.json({ code: "game_dataset_changed" }, { status: 409 });
      if (accuracy === "conflict") return Response.json({ error: "Conflict" }, { status: 409 });
      if (searchParams.has("end")) return Response.json({ ...reply, revision, start: "2026-02-06",
        end: "2026-03-07", earliest: "2026-02-06", days: [], coverage: [], pending: 0 });
      return Response.json({ ...reply, revision });
    }
    if (pathname === "/api/games/tactical-impact") {
      const basis = Number(searchParams.get("revision"));
      reports.push(basis);
      if (basis === 9) return Response.json({ error: "Stale" }, { status: 409 });
      return Response.json({ ...impact, revision: basis, candidates: [candidate(reports.length, "Fork", 60)] });
    }
    return Response.json({}, { status: 404 });
  });
  const props = { dataset: reply.dataset, onPracticeSet: entries => launches.push(entries),
    onDatasetChanged: () => { changed++; } };
  const launch = () => document.querySelector(".trend-launch");
  await render(props);
  assert.ok(launch());
  accuracy = "down";
  await fire();
  assert.match(document.body.textContent, /Showing the last update. Accuracy offline/);
  assert.ok(launch(), "a valid impact reply must remain actionable");
  assert.match(document.querySelector("table").textContent, /Major \/ 100.*33.3/);
  await fire();
  assert.deepEqual(reports, [8, 8, 8], "independent impact keeps polling");
  await click("Practise recommended set");
  assert.equal(launches.at(-1)[0].puzzle, "p3", "use the new impact response");
  accuracy = "hold";
  await click("Retry");
  assert.ok(launch(), "manual retry must not unmount the working impact view");
  accuracy = "ok";
  await act(async () => releaseRetry());
  assert.deepEqual(reports, [8, 8, 8], "same basis needs no new impact read on retry");
  revision = 9;
  await fire();
  assert.equal(reports.at(-1), 9);
  assert.equal(launch(), null);
  assert.match(document.body.textContent, /Analysis has changed/);
  revision = 10;
  await click("Reload trends");
  assert.ok(launch());
  await click("30 days");
  assert.ok(launch());
  const beforeHistory = reports.length;
  await click("Previous 30 days");
  assert.equal(launch(), null);
  assert.equal(reports.length, beforeHistory);
  await click("Next 30 days");
  assert.ok(launch());
  accuracy = "conflict";
  await fire();
  assert.equal(launch(), null, "409 invalidates the previous accuracy basis");
  accuracy = "ok";
  await click("Retry");
  assert.ok(launch());
  accuracy = "profile";
  await fire();
  assert.equal(changed, 1);
  assert.equal(launch(), null, "profile invalidation discards old recommendations");
});
