// UTC arithmetic on the archive's calendar dates, independent of local time and DST.
const dayMs = 86400000;
const stamp = day => Date.parse(day + "T00:00:00Z") / dayMs;
const iso = day => new Date(day * dayMs).toISOString().slice(0, 10);
const validDay = value => Number.isInteger(stamp(value)) && iso(stamp(value)) === value;
export const previousDay = day => iso(stamp(day) - 1);
export const count = value => Number.isSafeInteger(value) && value >= 0;
export const outcomes = { found: "Found", missed: "Missed", equivalent: "Equivalent alternative" };

export function decodeTrends(reply, dataset) {
  const within = date => validDay(date) && stamp(date) >= stamp(reply.start) - 179 && date <= reply.end;
  const motifs = new Set();
  if (reply?.dataset !== dataset || !count(reply.revision) || !validDay(reply.start) || !validDay(reply.end) ||
      reply.start > reply.end || stamp(reply.end) - stamp(reply.start) >= 3650 ||
      !(reply.earliest === null || validDay(reply.earliest)) || ![reply.undated, reply.pending].every(count) ||
      !Array.isArray(reply.coverage) || !Array.isArray(reply.days) ||
      !reply.coverage.every(row => within(row.day) && count(row.games) && count(row.complete) && row.complete <= row.games) ||
      !reply.days.every(row => within(row.day) && typeof row.motif === "string" && row.motif &&
        motifs.add(row.motif).size <= 32 && [row.found, row.missed, row.equivalent].every(count))) {
    throw new Error("The tactical trends reply was incomplete.");
  }
  return reply;
}

const empty = () => ({ found: 0, missed: 0, equivalent: 0, games: 0, complete: 0 });
function add(total, row, sign = 1) {
  if (row) {
    total.found += sign * row.found;
    total.missed += sign * row.missed;
    total.equivalent += sign * row.equivalent;
    total.games += sign * row.games;
    total.complete += sign * row.complete;
  }
}

function measure(total) {
  const attempts = total.found + total.missed;
  return { ...total, opportunities: attempts + total.equivalent,
    accuracy: attempts ? 100 * total.found / attempts : null, partial: total.complete < total.games };
}

export function summarize(reply, windowDays) {
  const first = stamp(reply.start);
  const last = stamp(reply.end);
  const coverage = new Map(reply.coverage.map(row => [stamp(row.day), row]));
  const daily = new Map([["", new Map()]]);
  for (const row of reply.days) {
    const day = stamp(row.day);
    for (const motif of ["", row.motif]) {
      if (!daily.has(motif)) daily.set(motif, new Map());
      const bucket = daily.get(motif);
      if (!bucket.has(day)) bucket.set(day, empty());
      add(bucket.get(day), { ...row, games: 0, complete: 0 });
    }
  }
  const series = [];
  for (const [motif, days] of daily) {
    const period = empty(), rolling = empty(), prior = empty();
    const bucket = day => ({ ...empty(), ...days.get(day), ...coverage.get(day) });
    const points = [];
    const seed = Math.min(first - windowDays + 1, last - 2 * windowDays + 1);
    for (let day = seed; day <= last; day++) {
      const row = bucket(day);
      add(rolling, row);
      // Removing before the start of this calculation would subtract unseen evidence.
      if (day - windowDays >= seed) add(rolling, bucket(day - windowDays), -1);
      if (day > last - 2 * windowDays && day <= last - windowDays) add(prior, row);
      if (day >= first) {
        add(period, row);
        points.push({ ...measure(rolling), start: iso(day - windowDays + 1), end: iso(day) });
      }
    }
    const previous = measure(prior);
    const current = points.at(-1);
    const delta = previous.accuracy == null || current.accuracy == null ? null : current.accuracy - previous.accuracy;
    series.push({ motif, points, period: measure(period), delta, partialComparison: previous.partial || current.partial });
  }
  return series.sort((a, b) => Number(Boolean(a.motif)) - Number(Boolean(b.motif)) ||
    b.period.opportunities - a.period.opportunities || a.motif.localeCompare(b.motif));
}
