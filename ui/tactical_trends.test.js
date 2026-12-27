import { test } from "node:test";
import assert from "node:assert/strict";
import { decodeTrends, summarize } from "./src/tactical_trends.js";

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
