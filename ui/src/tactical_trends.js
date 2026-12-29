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
      reply.start > reply.end || stamp(reply.end) - stamp(reply.start) >= 1095 ||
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
    series.push({ motif, points, period: measure(period), previous, delta, partialComparison: previous.partial || current.partial });
  }
  return series.sort((a, b) => Number(Boolean(a.motif)) - Number(Boolean(b.motif)) ||
    b.period.opportunities - a.period.opportunities || a.motif.localeCompare(b.motif));
}

// Join by family, never by a ranking that can change between windows.
export function dashboardRows(data, includeQuarter) {
  const months = new Map(summarize(data, 30).map(row => [row.motif, row]));
  const quarters = includeQuarter && new Map(summarize(data, 90).map(row => [row.motif, row]));
  return summarize(data, 7).map(week => {
    const { motif, period } = week;
    const month = months.get(motif);
    const recent = week.points.at(-1), baseline = month.points.at(-1);
    const gap = recent.accuracy == null || baseline.accuracy == null ? null : recent.accuracy - baseline.accuracy;
    return { motif, period, recent, baseline, gap, windows: { 7: week, 30: month, 90: quarters && quarters.get(motif) } };
  }).filter(row => !row.motif || row.period.opportunities || row.baseline.opportunities);
}

// TempoDataTable applies direction to the returned value. Keep missing facts
// last and prefer larger weekly samples in ties in either direction.
export function compareMetric(metric, descending) {
  const stable = descending ? -1 : 1;
  return (a, b) => {
    const left = metric(a), right = metric(b);
    if (left != null && right != null && left !== right) return left - right;
    return stable * (Number(left == null) - Number(right == null) ||
      (b.recent.found + b.recent.missed) - (a.recent.found + a.recent.missed) || a.motif.localeCompare(b.motif));
  };
}

export function decodeImpact(reply, basis) {
  const motifs = new Set();
  const text = s => typeof s === "string" && s.length > 0;
  const swing = n => Number.isFinite(n) && n >= 0 && n <= 100;
  if (reply?.dataset !== basis.dataset || reply.revision !== basis.revision || reply.end !== basis.end ||
      reply.start !== iso(stamp(basis.end) - 29) || !count(reply.games) || !count(reply.complete) || reply.complete > reply.games ||
      !Array.isArray(reply.rows) || reply.rows.length > 33 || !reply.rows.every(row =>
        typeof row.motif === "string" && !motifs.has(row.motif) && motifs.add(row.motif) &&
        [row.found, row.missed, row.equivalent, row.scored, row.major, row.wins, row.draws, row.losses, row.unknown].every(count) &&
        row.scored <= row.missed && row.major <= Math.min(row.scored, reply.games) &&
        row.wins + row.draws + row.losses + row.unknown === row.major &&
        (row.scored ? swing(row.average_swing) : row.average_swing === null)) || !motifs.has("") ||
      !Array.isArray(reply.candidates) || reply.candidates.length > 360 || !reply.candidates.every(row =>
        row.dataset === reply.dataset && [row.puzzle, row.revision, row.game, row.motif].every(text) &&
        motifs.has(row.motif) && count(row.ply) && row.ply < 1024 && validDay(row.played_day) &&
        row.played_day >= reply.start && row.played_day <= reply.end &&
        typeof row.major === "boolean" && (row.swing === null ? !row.major : swing(row.swing)) && ["win", "loss", "draw", "unknown"].includes(row.result))) {
    throw new Error("The tactical impact reply was incomplete.");
  }
  return reply;
}

export function practiceSet(candidates, motif, previous) {
  const recent = new Set(previous);
  const selected = [], games = new Set(), puzzles = new Set(), counts = new Map();
  const resultOrder = { loss: 0, draw: 1, win: 2, unknown: 3 };
  const eligible = candidates.filter(row => !motif || row.motif === motif).sort((a, b) =>
    (b.swing ?? -1) - (a.swing ?? -1) || resultOrder[a.result] - resultOrder[b.result] ||
    b.played_day.localeCompare(a.played_day) || a.game.localeCompare(b.game) || a.ply - b.ply);
  const unscored = row => row.swing === null && ["loss", "draw"].includes(row.result);
  const distinct = (a, b) => a.game !== b.game && a.puzzle !== b.puzzle;
  function fits(row, extra, first) {
    const used = (counts.get(row.motif) ?? 0) + Number(extra?.motif === row.motif) + Number(first?.motif === row.motif);
    return (motif || used < 3) && !games.has(row.game) && !puzzles.has(row.puzzle) &&
      (!extra || distinct(row, extra)) && (!first || distinct(row, first));
  }
  // Preserve one compatible pair before spending the last places in a
  // family. Only reconsider the pair when a higher-ranked major needs it.
  function reserve(pool, limit, extra) {
    if (!limit) return [];
    const options = pool.filter(row => fits(row, extra));
    if (limit === 2) {
      for (let i = 0; i < options.length; i++) {
        const first = options[i];
        const second = options.find((row, j) => j > i && fits(row, extra, first));
        if (second) return [first, second];
      }
    }
    return options.slice(0, 1);
  }
  function add(row) {
    selected.push(row);
    games.add(row.game);
    puzzles.add(row.puzzle);
    counts.set(row.motif, (counts.get(row.motif) ?? 0) + 1);
  }
  // Exhaust the unseen pool first. With sparse evidence, use other real
  // misses rather than inferring a swing or relaxing the diversity limits.
  for (const repeat of [false, true]) {
    const pool = eligible.filter(row => recent.has(row.puzzle) === repeat);
    const pending = pool.filter(unscored);
    const slots = Math.min(10 - selected.length, Math.max(0, 2 - selected.filter(unscored).length));
    let reserved = reserve(pending, slots);
    for (const row of pool) {
      if (selected.length >= 10 - reserved.length || selected.filter(item => item.major).length >= 8) break;
      if (!row.major || !fits(row)) continue;
      if (reserved.some(item => item.motif === row.motif || !distinct(item, row))) {
        const replacement = reserve(pending, reserved.length, row);
        if (replacement.length < reserved.length) continue;
        reserved = replacement;
      }
      add(row);
    }
    reserved.forEach(add);
    for (const row of pool) {
      if (selected.length >= 10) break;
      if (fits(row)) add(row);
    }
  }
  return selected;
}

export function shuffledAddresses(set) {
  const entries = set.map(({ dataset, puzzle, revision, game, ply, motif, played_day }) =>
    ({ dataset, puzzle, revision, game, ply, motif, played_day }));
  for (let i = entries.length - 1; i > 0; i--) {
    const j = Math.floor(Math.random() * (i + 1));
    [entries[i], entries[j]] = [entries[j], entries[i]];
  }
  return entries;
}
