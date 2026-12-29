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
  const unscored = row => row.swing === null && ["loss", "draw"].includes(row.result);
  const eligible = candidates.filter(row => !motif || row.motif === motif).sort((a, b) =>
    Number(recent.has(a.puzzle)) - Number(recent.has(b.puzzle)) ||
    (b.swing ?? -1) - (a.swing ?? -1) || resultOrder[a.result] - resultOrder[b.result] ||
    b.played_day.localeCompare(a.played_day) || a.game.localeCompare(b.game) || a.ply - b.ply);

  // Prefer a complete set, then fewer repeats, then the 8+2 mix. A tie
  // retains the first (highest ranked) compatible choices. The last term
  // protects unscored places when fewer than eight majors fit.
  function rank(size, fresh, major, pending, limit = size) {
    const reserved = Math.min(2, pending, size);
    const filled = Math.min(limit, Math.min(8, major) + reserved);
    return ((size * 11 + Math.min(size, fresh)) * 11 + filled) * 3 + reserved;
  }
  const cap = motif ? 10 : 3;
  const fits = row => (counts.get(row.motif) ?? 0) < cap && !games.has(row.game) && !puzzles.has(row.puzzle);
  const perfect = rank(10, 10, 8, 2);
  function add(row) {
    selected.push(row);
    games.add(row.game);
    puzzles.add(row.puzzle);
    counts.set(row.motif, (counts.get(row.motif) ?? 0) + 1);
  }
  // Up to 360 candidates. Explore at most ten levels and 40,000 candidate
  // inspections including feasibility scans. On exhaustion keep the best
  // valid set already found. Never relax a family, game or puzzle limit.
  let budget = 40000;
  // Seed the search with a reserved pair before walking the ranked list.
  // Even when budget runs out in a dense prefix, late unknowns get a turn.
  let reservedCount = 0;
  for (const repeat of [false, true]) {
    for (const reserve of [true, false]) {
      for (const row of eligible) {
        if (--budget < 0 || selected.length === 10) break;
        if (recent.has(row.puzzle) !== repeat || !fits(row)) continue;
        if (reserve && (!unscored(row) || reservedCount >= 2)) continue;
        add(row);
        if (unscored(row)) reservedCount++;
      }
    }
  }
  let best = selected.splice(0);
  // A ranked solution with the same score beats this provisional choice.
  let bestRank = rank(best.length, best.filter(row => !recent.has(row.puzzle)).length,
    best.filter(row => row.major).length, reservedCount) - 1;
  games.clear();
  puzzles.clear();
  counts.clear();

  function search(start, fresh, major, pending) {
    const current = rank(selected.length, fresh, major, pending);
    if (current > bestRank) {
      bestRank = current;
      best = selected.slice();
    }
    if (selected.length === 10 || bestRank === perfect || budget <= 0) return;

    const free = 10 - selected.length;
    const quota = Math.min(8, major) + Math.min(2, pending);
    if (rank(10, fresh + free, 8, pending + free, quota + free) <= bestRank) return;

    // Ignore collisions among remaining candidates to get an upper bound.
    // Revisit an earlier high swing only if a better mix can still fit.
    let size = selected.length, unused = fresh, high = major, low = pending;
    const capacity = new Map(), unscoredCapacity = new Map();
    for (let i = start; i < eligible.length; i++) {
      if (--budget < 0) return;
      const row = eligible[i];
      if (!fits(row)) continue;
      const used = capacity.get(row.motif) ?? counts.get(row.motif) ?? 0;
      if (used < cap) {
        capacity.set(row.motif, used + 1);
        size++;
      }
      if (!recent.has(row.puzzle)) unused++;
      if (row.major) high++;
      if (unscored(row)) {
        const taken = unscoredCapacity.get(row.motif) ?? counts.get(row.motif) ?? 0;
        if (taken < cap) {
          unscoredCapacity.set(row.motif, taken + 1);
          low++;
        }
      }
    }
    const room = Math.min(10, size) - selected.length;
    const ceiling = rank(selected.length + room, Math.min(unused, fresh + room), high,
      Math.min(low, pending + room), quota + room);
    for (let i = start; i < eligible.length && bestRank < ceiling; i++) {
      if (--budget < 0) return;
      const row = eligible[i];
      if (!fits(row)) continue;
      const used = counts.get(row.motif) ?? 0;
      add(row);
      search(i + 1, fresh + Number(!recent.has(row.puzzle)), major + Number(row.major), pending + Number(unscored(row)));
      counts.set(row.motif, used);
      puzzles.delete(row.puzzle);
      games.delete(row.game);
      selected.pop();
    }
  }
  search(0, 0, 0, 0);
  return best;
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
