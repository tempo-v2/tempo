const { spawnFixture, stopFixture } = require("./qualification_process.cjs");
// Usage: node tools/qualify_opening_line.cjs CANDIDATE [--case NAME | --predecessor TEMPO]
// The server, authored content, Learning fixtures and Queue reservations are disposable.
// Set TEMPO_QUALIFY_DESKTOP_ONLY=1 when the private listener port is already in use.
const assert = require("node:assert/strict");
const { execFileSync } = require("node:child_process");
const { once } = require("node:events");
const { randomUUID } = require("node:crypto");
const fs = require("node:fs");
const { createServer, request } = require("node:http");
const net = require("node:net");
const os = require("node:os");
const path = require("node:path");
const { chromium } = require("playwright-core");
const { Chess } = require("../ui/node_modules/chess.js");

const [candidateInput, option, optionValue] = process.argv.slice(2);
assert.ok(candidateInput && (!option || ["--case", "--predecessor"].includes(option) && optionValue),
  "Expected CANDIDATE [--case NAME | --predecessor TEMPO]");
const candidate = path.resolve(candidateInput);
const selectedCase = option === "--case" ? optionValue : null;
const predecessor = option === "--predecessor" ? path.resolve(optionValue) : null;
const pause = ms => new Promise(resolve => setTimeout(resolve, ms));
const button = (page, name) => page.getByRole("button", { name, exact: true });
const piano = ["e2e4", "e7e5", "g1f3", "b8c6", "f1c4", "f8c5", "c2c3", "g8f6", "d2d4", "e5d4", "c3d4"];
const knights = ["e2e4", "e7e5", "g1f3", "b8c6", "f1c4", "g8f6", "d2d3", "f8c5", "e1g1", "d7d6", "b1c3"];
const fantasy = ["e2e4", "c7c6", "d2d4", "d7d5", "f2f3", "e7e6", "b1c3", "g8f6", "c1e3"];
const sharedTransposition = ["e2e4", "b8c6", "g1f3", "e7e5", "f1c4", "f8c5", "c2c3", "d7d6", "d2d4"];
const independentContinuation = [...piano.slice(0, 5), "g8f6", "c2c3", "f8c5", "d2d4"];
const exercisePath = "**/api/study/opening-line";
const studyEditCases = ["study-edit", "study-edit-untitled", "study-edit-renamed", "study-edit-issued", "study-edit-unmissed",
  "study-edit-late-receipt", "study-edit-shared"];
const sharedEditCases = ["study-edit-shared", "edit-line-shared"];
const blackLabelCases = {
  "black-sicilian-label": ["Sicilian qualification", "c7c5"],
  "black-french-label": ["French qualification", "e7e6"],
};
const cases = [...Object.keys(blackLabelCases), "italian", "screenshot-context", "unknown-prefix", "recall-miss", "recovery", "recovery-isolation", "retained-arrival", "drill", "drill-without-games", "edit-line", "edit-line-shared", "edit-move-review", "repertoire-library", ...studyEditCases];
if (selectedCase) assert.ok(cases.includes(selectedCase), "Unknown --case");

function position(moves, count = moves.length) {
  const game = new Chess();
  for (const move of moves.slice(0, count)) game.move({ from: move.slice(0, 2), to: move.slice(2, 4), promotion: move[4] });
  return game;
}
const positionKey = fen => fen.split(" ").slice(0, 4).join(" ");

async function editReceipt(api, dataset, reply) {
  if (reply.kind !== "pending") return reply;
  const query = new URLSearchParams({ dataset, command: reply.command });
  for (let poll = 0; poll < 120; poll++) {
    const status = await api("openings/edit/status?" + query);
    if (status.kind === "saved") return status.receipt;
    assert.equal(status.kind, "pending", JSON.stringify(status));
    await pause(100);
  }
  assert.fail("Opening edit did not publish");
}

async function replaceReply(api, line, ply, movement) {
  const command = { kind: "replace_reply", dataset: line.dataset, line_id: line.id, revision: line.revision,
    ply, movement, request: randomUUID() };
  return editReceipt(api, line.dataset, await api("openings/edit", command));
}

function sqlite(database, script, values = {}) {
  return JSON.parse(execFileSync("python3", ["-c", `import sqlite3,json,sys,time
con=sqlite3.connect(sys.argv[1],timeout=10)
con.execute('PRAGMA foreign_keys=ON')
v=json.loads(sys.argv[2])
${script}
con.commit()
`, database, JSON.stringify(values)], { encoding: "utf8" }));
}
const snapshot = db => sqlite(db, `print(json.dumps({
 'learning':con.execute('SELECT card_id,stability,difficulty,last_at,due_at FROM learning ORDER BY card_id').fetchall(),
 'grades':con.execute('SELECT count(*) FROM attempts WHERE result IS NOT NULL').fetchone()[0],
 'receipts':con.execute('SELECT count(*) FROM opening_session_receipt').fetchone()[0],
 'coverage':con.execute('SELECT count(*) FROM opening_session_coverage').fetchone()[0]
}))`);

async function assertSharedEdit(api, database, bookPath, movement) {
  const lines = await api(bookPath + "/lines");
  const routes = Object.fromEntries(lines.map(line => [line.name, line.route.moves]));
  assert.deepEqual(routes, {
    "Context qualification": [...piano.slice(0, 6), movement],
    "Transposed line": [...sharedTransposition.slice(0, 6), movement],
    "Independent line": independentContinuation,
  });
  const active = sqlite(database, `print(json.dumps({
 ' '.join(fen.split(' ')[:4]):json.loads(answers) for fen,answers in
 con.execute("SELECT fen,answers FROM active_cards WHERE kind='opening'")
}))`);
  assert.deepEqual(active[positionKey(position(piano, 6).fen())], [movement]);
  assert.deepEqual(active[positionKey(position(piano, 8).fen())], ["d2d4"], "Independent support keeps the reply active");
  assert.equal(active[positionKey(position(piano, 10).fen())], undefined, "Study cannot reach the discarded tail");
  assert.equal(active[positionKey(position(sharedTransposition, 8).fen())], undefined);
}

async function port() {
  const server = net.createServer().listen(0, "127.0.0.1");
  await once(server, "listening");
  const found = server.address().port;
  await new Promise(resolve => server.close(resolve));
  return found;
}
async function privateProxy() {
  const host = "lean.example.ts.net:10000";
  const server = createServer((req, res) => {
    const headers = { ...req.headers, host, "x-forwarded-host": host,
      "x-forwarded-proto": "https", "tailscale-user-login": "owner@example.com" };
    if (req.headers.origin === "http://" + req.headers.host) headers.origin = "https://" + host;
    const relay = request("http://127.0.0.1:41824" + req.url, { method: req.method, headers }, reply => {
      res.writeHead(reply.statusCode, reply.headers);
      reply.pipe(res);
    });
    relay.on("error", error => res.destroy(error));
    req.pipe(relay);
  }).listen(0, "127.0.0.1");
  await once(server, "listening");
  return { server, origin: "http://127.0.0.1:" + server.address().port };
}
async function fixture(name, mobile, run, binary = candidate) {
  const directory = fs.mkdtempSync(path.join(os.tmpdir(), "tempo-opening-"));
  const database = path.join(directory, "fixture.sqlite3");
  const origin = "http://127.0.0.1:" + await port();
  const env = { ...process.env };
  delete env.TEMPO_LEAN_WEB_ORIGIN;
  delete env.TEMPO_LEAN_WEB_TAILSCALE_LOGIN;
  const privateSurface = mobile && !["repertoire-library", "edit-move-review"].includes(name);
  if (privateSurface) Object.assign(env, {
    TEMPO_LEAN_WEB_ORIGIN: "https://lean.example.ts.net:10000",
    TEMPO_LEAN_WEB_TAILSCALE_LOGIN: "owner@example.com",
  });
  const api = async (endpoint, body) => {
    const response = await fetch(origin + "/api/" + endpoint, body === undefined ? {} : {
      method: "POST", headers: { "Content-Type": "application/json", Origin: origin }, body: JSON.stringify(body),
    });
    if (!response.ok) throw new Error(`${endpoint}: ${response.status} ${await response.text()}`);
    return response.json();
  };
  let proxy;
  let service;
  let servingPredecessor = false;
  let log = "";
  async function startService(executable) {
    servingPredecessor = executable !== candidate;
    service = spawnFixture(executable, ["serve", database, new URL(origin).port, "--no-worker"],
      { env, stdio: ["ignore", "ignore", "pipe"] });
    service.stderr.on("data", bytes => { log = (log + bytes).slice(-20000); });
    let startupError;
    for (let n = 0; ; n++) {
      if (await api("health").then(() => true).catch(error => { startupError = error; return false; })) break;
      if (n === 500 || service.exitCode !== null) throw new Error("Fixture server did not start\n" + startupError + "\n" + log);
      await pause(20);
    }
  }
  async function stopService() {
    const previous = service;
    service = undefined;
    await stopFixture(previous, { requireAcknowledgement: !servingPredecessor });
  }
  async function replaceService() {
    await stopService();
    execFileSync(candidate, ["migrate-games", database], { timeout: 15000 });
    await startService(candidate);
  }
  try {
    await startService(binary);
    await api("settings/new-openings", { paused: false, ordering: "standard", opening_limit: 0, tactic_limit: 0 });
    const blackLabel = blackLabelCases[name];
    const blackArrival = name === "retained-arrival" || Boolean(blackLabel);
    if (blackArrival) await api("settings/opening-playback", { delay_ms: 750 });
    const route = name === "edit-move-review" ? [...piano.slice(0, 4), "d2d3", "g8f6", "f1e2", "f8e7", "e1g1"]
      : blackLabel ? ["e2e4", blackLabel[1]]
      : blackArrival ? fantasy.slice(0, 2) : name === "screenshot-context" ? fantasy
      : studyEditCases.includes(name) && !sharedEditCases.includes(name) ? piano.slice(0, 7) : piano;
    const saved = await api("openings", {
      name: blackLabel?.[0] ?? "Context qualification",
      color: blackArrival ? "black" : "white", route: { fen: "", moves: route },
    });
    const bookPath = "openings/repertoires/" + encodeURIComponent(saved.id) + (blackArrival ? "/black" : "/white");
    if (name === "edit-move-review") {
      await run({ origin, api, database, route, bookPath, initial: snapshot(database) });
      return;
    }
    if (blackLabel) {
      const [otherName, reply] = Object.values(blackLabelCases).find(other => other !== blackLabel);
      await api("openings", { name: otherName, color: "black", route: { fen: "", moves: ["e2e4", reply] } });
      const shared = sqlite(database, `print(json.dumps(con.execute("""
       SELECT count(*),count(DISTINCT repertoire_id),count(DISTINCT position_id)
       FROM active_cards WHERE color='black' AND kind='opening'
      """).fetchone()))`);
      assert.deepEqual(shared, [2, 2, 1]);
    }
    if (name === "italian") await api("openings", {
      name: "Two Knights qualification", color: "white", route: { fen: "", moves: knights }, source_opening: saved.id,
    });
    if (sharedEditCases.includes(name)) {
      assert.equal(positionKey(position(route, 6).fen()), positionKey(position(sharedTransposition, 6).fen()));
      assert.equal(positionKey(position(route, 8).fen()), positionKey(position(independentContinuation, 8).fen()));
      for (const [name, moves] of [["Transposed line", sharedTransposition], ["Independent line", independentContinuation]]) {
        await api("openings", { name, color: "white", route: { fen: "", moves }, source_opening: saved.id });
      }
    }
    if (name === "study-edit-renamed") {
      const [line] = await api(bookPath + "/lines");
      const changed = await replaceReply(api, line, 6, "d2d3");
      await replaceReply(api, { ...line, ...changed }, 6, "c2c3");
      sqlite(database, `now=int(time.time())
con.execute("INSERT INTO learning SELECT id,4,5,?,? FROM cards c WHERE answers=json_array('d2d3') AND NOT EXISTS (SELECT 1 FROM active_cards a WHERE a.id=c.id)",
            (now-172800,now+86400))
assert con.execute('SELECT changes()').fetchone()[0]==1
print(json.dumps(None))`);
    }
    const routes = name === "italian" ? [piano, knights] : [route];
    const targets = routes.map(moves => positionKey(position(moves, blackArrival ? 1 : 6).fen()));
    const prefixPlies = blackArrival ? [1] : [0, 2, 4, 6];
    const learned = [...new Set(routes.flatMap(moves => prefixPlies.map(ply => positionKey(position(moves, ply).fen()))))];
    const seed = sqlite(database, `now=int(time.time())
assert con.execute('SELECT count(*) FROM attempts').fetchone()[0]==0
assert con.execute('SELECT count(*) FROM games').fetchone()[0]==0
con.execute("UPDATE daily_day SET opening_limit=0,tactic_limit=0")
rows=con.execute("SELECT id,fen FROM active_cards WHERE kind='opening' AND (? IS NULL OR repertoire_id=?)",
                 (v['repertoire'],v['repertoire'])).fetchall()
by_position={' '.join(fen.split(' ')[:4]):card for card,fen in rows}
for key in v['learned']:
 if key!=v['unknown']:
  con.execute('INSERT INTO learning VALUES(?,3,5,?,?)',(by_position[key],now-172800,now-86400 if key in v['targets'] else now+86400))
# Simulate a day opened after the fixture Learning facts were created.
con.execute('UPDATE daily_day SET high_water=(SELECT sequence FROM daily_clock),due_head=NULL')
first=by_position[v['targets'][0]]
con.execute("INSERT INTO queue_pending SELECT card_id,kind,availability_version,0,0,NULL FROM prepared_queue WHERE card_id=?",(first,))
print(json.dumps({'targets':[by_position[key] for key in v['targets']],'prefix':[by_position[key] for key in v['learned'] if key not in v['targets']]}))`,
      { learned, targets, repertoire: blackLabel ? saved.id : null, unknown: name === "unknown-prefix" ? learned[0]
        : name === "study-edit-unmissed" ? targets[0] : null });
    for (let n = 0; ; n++) {
      if ((await api("study/counts"))?.preparing === false) break;
      if (n === 600) throw new Error("Fixture queue did not prepare\n" + log);
      await pause(50);
    }
    if (privateSurface) proxy = await privateProxy();
    await run({ origin: proxy?.origin ?? origin, api, database, route, seed, bookPath, initial: snapshot(database), replaceService });
  } catch (error) {
    error.message += "\nServer log:\n" + log;
    throw error;
  } finally {
    if (proxy) await new Promise(resolve => proxy.server.close(resolve));
    await stopService();
    fs.rmSync(directory, { recursive: true, force: true });
  }
}

async function qualifyPredecessorEdit(browser, accepted) {
  await fixture("predecessor-edit", false, async ({ origin, api, database, bookPath, replaceService }) => {
    const context = await browser.newContext({ viewport: { width: 1280, height: 900 } });
    try {
      let page = await context.newPage();
      page.setDefaultTimeout(8000);
      const namedLibrary = sqlite(database, "print(con.execute('PRAGMA user_version').fetchone()[0])") >= 48;
      const predecessorLines = namedLibrary ? bookPath + "/lines" : "openings";
      const lineState = lines => lines.map(({ repertoire_example, ...line }) => line);
      const [original] = await api(predecessorLines);
      const key = "tempo-line-edit:" + original.dataset;
      const before = sqlite(database, "print(con.execute('SELECT count(*) FROM gap_save_receipt').fetchone()[0])");
      const posted = Promise.withResolvers();
      await page.route("**/api/openings/edit", async intercepted => {
        const command = intercepted.request().postDataJSON();
        let receipt = null;
        if (accepted) {
          const response = await intercepted.fetch();
          assert.equal(response.status(), 200);
          receipt = await response.json();
        }
        await intercepted.abort();
        posted.resolve({ command, receipt });
      }, { times: 1 });
      await page.goto(origin);
      await button(page, "Openings").click();
      if (namedLibrary) await button(page, "Browse moves in Context qualification (white)").click();
      await button(page, "Edit line Context qualification").click();
      const notation = page.getByLabel("Line moves");
      await notation.fill((await notation.inputValue()).replace(/cxd4$/, "e5"));
      await button(page, "Save changes").click();
      await button(page, "Retry save").waitFor();
      const { command, receipt } = await posted.promise;
      assert.deepEqual(command, { dataset: original.dataset, line_id: original.id,
        revision: original.revision, moves: [...original.route.moves.slice(0, -1), "e4e5"] });
      const entry = await page.evaluate(key => localStorage.getItem(key), key);
      assert.deepEqual(JSON.parse(entry), { name: original.name, command });
      const savedBeforeMigration = lineState(await api(predecessorLines));
      const receiptCount = () => sqlite(database, "print(con.execute('SELECT count(*) FROM gap_save_receipt').fetchone()[0])");
      const storedReceipt = () => sqlite(database, `print(json.dumps(con.execute(
 "SELECT reply FROM gap_save_receipt WHERE json_extract(reply,'$.id')=? AND json_extract(reply,'$.revision')=?",
 v).fetchone()[0]))`, [receipt.id, receipt.revision]);
      const originalReceipt = accepted ? storedReceipt() : null;
      assert.equal(receiptCount(), before + Number(accepted));

      await page.close();
      await replaceService();
      assert.deepEqual(lineState(await api(bookPath + "/lines")), savedBeforeMigration);
      page = await context.newPage();
      page.setDefaultTimeout(8000);
      // The journal stays on the original origin. Fetch the installed client
      // again in that same context after the release switched.
      await page.route("**/assets/app.js?*", intercepted => intercepted.continue());
      const asset = page.waitForResponse(response => new URL(response.url()).pathname === "/assets/app.js");
      await page.goto(origin);
      assert.match(await (await asset).text(), /superseded_opening_edit/);
      await button(page, "Openings").click();
      assert.equal(await page.evaluate(key => localStorage.getItem(key), key), entry);
      const delivery = page.waitForResponse(response => response.url().endsWith("/api/openings/edit")
        && response.request().method() === "POST");
      await button(page, "Retry save").click();
      const response = await delivery;
      assert.deepEqual(response.request().postDataJSON(), command);
      if (accepted) {
        assert.equal(response.status(), 200);
        const { repertoire, ...durableReceipt } = receipt;
        assert.deepEqual(JSON.parse(originalReceipt), durableReceipt);
        assert.deepEqual(await response.json(), JSON.parse(originalReceipt));
        assert.equal(storedReceipt(), originalReceipt);
        await page.getByText("Context qualification saved.", { exact: true }).waitFor();
      } else {
        assert.equal(response.status(), 409);
        assert.equal((await response.json()).code, "superseded_opening_edit");
        await page.getByText("Reopen the saved line to use the current editor.", { exact: true }).waitFor();
      }
      await page.waitForFunction(key => localStorage.getItem(key) === null, key);
      assert.deepEqual(lineState(await api(bookPath + "/lines")), savedBeforeMigration);
      assert.equal(receiptCount(), before + Number(accepted));
    } finally {
      await context.close();
    }
  }, predecessor);
}

const openingResponse = (page, kind, matches = () => true) => page.waitForResponse(async response => {
  if (!response.url().endsWith("/api/study/opening-line") || !response.ok() ||
      response.request().postDataJSON().action.kind !== kind) return false;
  return matches(await response.json());
});
async function ready(page, label) {
  await page.getByText(label, { exact: true }).waitFor();
  await page.waitForFunction(() => [...document.querySelectorAll("button")]
    .some(button => button.textContent === "Reveal answer" && !button.disabled));
}
async function move(page, movement, mobile, black = false) {
  const board = page.locator("cg-board");
  await board.scrollIntoViewIfNeeded();
  const box = await board.boundingBox();
  for (const square of [movement.slice(0, 2), movement.slice(2, 4)]) {
    const file = square.charCodeAt(0) - 97;
    const rank = Number(square[1]) - 1;
    const x = box.x + ((black ? 7 - file : file) + .5) * box.width / 8;
    const y = box.y + ((black ? rank : 7 - rank) + .5) * box.height / 8;
    if (mobile) await page.touchscreen.tap(x, y);
    else await page.mouse.click(x, y);
  }
}
async function playPrefix(page, movement, mobile) {
  await ready(page, "Your move");
  const accepted = openingResponse(page, "play");
  const advanced = openingResponse(page, "advance");
  await move(page, movement, mobile);
  const view = (await (await accepted).json()).view;
  assert.equal(view.opening.phase, "accepted");
  assert.equal(view.opening.feedback.rating, null);
  assert.equal(view.opening.assessment, null);
  await advanced;
}
async function finishTarget(page, movement, mobile) {
  await ready(page, "Your move");
  const response = openingResponse(page, "play");
  await move(page, movement, mobile);
  const view = (await (await response).json()).view;
  assert.equal(view.opening.phase, "complete");
  assert.equal(view.opening.index, 3);
  assert.equal(view.opening.prompts, 4);
  assert.equal(view.opening.feedback.rating, "Good");
  assert.equal(view.opening.feedback.moves.length, 1, "The exercise stops at its selected target");
  return view;
}
async function sameBoard(page, game) {
  const names = { p: "pawn", n: "knight", b: "bishop", r: "rook", q: "queen", k: "king" };
  const expected = game.board().flat().filter(Boolean).map(piece =>
    [piece.square, `${piece.color === "w" ? "white" : "black"} ${names[piece.type]}`]).sort();
  await page.waitForFunction(expected => JSON.stringify([...document.querySelectorAll("cg-board piece:not(.fading)")]
    .map(piece => [piece.cgKey, piece.cgPiece]).sort()) === JSON.stringify(expected), expected);
}
async function trackDrillMotion(page, squares) {
  await page.evaluate(squares => {
    const trace = { frames: [] };
    window.drillMotion = trace;
    function record(at) {
      if (window.drillMotion !== trace) return;
      const board = document.querySelector("cg-board");
      if (board) {
        const bounds = board.getBoundingClientRect();
        const pieces = [...board.querySelectorAll("piece:not(.fading)")];
        const control = [...document.querySelectorAll("button")].find(button => button.textContent === "Show move");
        const ranks = squares.map(pair => {
          const piece = pieces.find(piece => pair.includes(piece.cgKey));
          return piece ? (piece.getBoundingClientRect().top - bounds.top) / (bounds.height / 8) : null;
        });
        trace.frames.push({ at, ranks, animating: Boolean(board.querySelector("piece.anim")),
          locked: !control || control.disabled });
        trace.board ??= board;
      }
      requestAnimationFrame(record);
    }
    requestAnimationFrame(record);
  }, squares);
}

function assertMonotonePly(values, from, to) {
  const travel = values.filter(value => value !== null).map(rank => (rank - from) / (to - from));
  assert.ok(travel.some(ratio => ratio > .02 && ratio < .98), "The piece must visibly travel between squares");
  assert.ok(travel.every((ratio, i) => !i || ratio >= travel[i - 1] - .005),
    "The piece must move forward once: " + JSON.stringify(travel));
  assert.ok(Math.abs(travel.at(-1) - 1) < .005, JSON.stringify(travel));
}

async function failJournalCleanup(page, key) {
  await page.evaluate(key => {
    const remove = Storage.prototype.removeItem;
    window.failedOpeningCleanup = key;
    Storage.prototype.removeItem = function (name) {
      if (name === window.failedOpeningCleanup) throw new DOMException("Injected journal cleanup failure");
      return remove.call(this, name);
    };
  }, key);
}

async function allowJournalCleanup(page) {
  await page.evaluate(() => { window.failedOpeningCleanup = null; });
}

async function cleanControls(page) {
  for (const label of ["Review move", "Review after answer", "Review after line", "View source game",
    "Skip to your move", "Show solution", "Back to result", "Repeat this line", "Next move"]) {
    assert.equal(await button(page, label).count(), 0, label);
  }
  assert.equal(await page.getByText(/Repeat after \d+ cards|reviews? remaining in this line/).count(), 0);
}

async function journey(browser, name, mobile) {
  await fixture(name, mobile, async ({ origin, database, route, seed, initial, api, bookPath }) => {
    const phoneViewport = name === "drill" ? { width: 320, height: 640 } : { width: 390, height: 844 };
    const context = await browser.newContext(mobile
      ? { viewport: phoneViewport, isMobile: true, hasTouch: true }
      : { viewport: { width: 1280, height: 900 } });
    let page = await context.newPage();
    page.setDefaultTimeout(8000);
    await page.addInitScript(drill => {
      localStorage.setItem("tempo-v2-board-sounds", "false");
      if (drill) localStorage.setItem("tempo-v2-piece-glide-ms", "500");
    }, name === "drill" || name === "drill-without-games");
    const commands = [], forbidden = [], faults = [], wrongViews = [];
    page.on("pageerror", error => faults.push(error.message));
    page.on("request", request => {
      const endpoint = new URL(request.url()).pathname;
      if (endpoint === "/api/study/opening-line") commands.push(request.postDataJSON());
      if (/^\/api\/study\/\d+\//.test(endpoint) || /^\/api\/(openings|repertoires)(\/|$)/.test(endpoint) ||
          endpoint.startsWith("/api/games")) forbidden.push(endpoint);
    });
    page.on("response", async response => {
      if (!/\/api\/study(?:\/next)?$/.test(response.url()) || !response.ok()) return;
      const view = await response.json().catch(() => null);
      if (view?.kind === "opening" && view.activity_mode !== "opening_line") wrongViews.push(view);
    });
    try {
      if (name === "edit-move-review") {
        const [original] = await api(bookPath + "/lines");
        const sibling = ["e2e4", "e7e5", "g1f3", "g8f6", "f1c4"];
        await api("openings", {
          name: "Petrov Bishop Setup", color: "white", route: { fen: "", moves: sibling },
          destination: { kind: "existing", repertoire_id: original.repertoire_id },
        });
        const reviewBoard = position(route, 4);
        const fen = reviewBoard.fen();
        const castleFen = position(route, 8).fen();
        const requests = { engine: 0, similarity: 0, masters: 0, edits: [] };
        const heldEngine = Promise.withResolvers();
        const castleEngineStarted = Promise.withResolvers();
        const releaseCastle = Promise.withResolvers();
        const castleClosed = Promise.withResolvers();
        let castleCalls = 0;
        const companion = net.createServer(socket => {
          socket.setEncoding("utf8");
          let message = "";
          socket.on("error", () => {});
          socket.on("data", async bytes => {
            message += bytes;
            if (!message.endsWith("\n")) return;
            const request = JSON.parse(message);
            if (request.fen === castleFen) {
              if (++castleCalls === 1) {
                socket.once("close", () => castleClosed.resolve());
                castleEngineStarted.resolve();
                await releaseCastle.promise;
              }
              if (!socket.destroyed) socket.end('{"status":"unavailable"}\n');
              return;
            }
            const lines = reviewBoard.moves({ verbose: true }).map(({ lan }) => ({
              first_move: lan, score: { kind: "centipawns", white: lan === "f1c4" ? 60 : lan === "d2d3" ? -8 : -50 },
            }));
            if (++requests.engine === 1) await heldEngine.promise;
            if (socket.destroyed) return;
            if (!("mode" in request)) {
              return socket.end(JSON.stringify({ status: "ranked", first_moves: ["f1c4", "f1b5"] }) + "\n");
            }
            assert.deepEqual(request, { fen, mode: "line_review_roots" });
            socket.end(JSON.stringify({ status: "evaluated", engine: "Stockfish", depth: 8, lines }) + "\n");
          });
        }).listen(path.join(path.dirname(database), "fixture.tq", "engine"));
        await once(companion, "listening");
        await page.route("**/api/openings/similar-moves", intercepted => {
          if (intercepted.request().postDataJSON().fen !== castleFen) requests.similarity++;
          return intercepted.continue();
        });
        await page.route("https://explorer.lichess.org/masters?*", async intercepted => {
          const url = new URL(intercepted.request().url());
          assert.equal(url.searchParams.get("topGames"), "0");
          assert.equal(intercepted.request().headers().cookie, undefined);
          if (url.searchParams.get("fen") === castleFen) {
            return intercepted.fulfill({ headers: { "Access-Control-Allow-Origin": "*" },
              json: { moves: [{ uci: "e1h1", white: 50, draws: 40, black: 10 }] } });
          }
          assert.equal(url.searchParams.get("fen"), fen);
          if (++requests.masters === 1) return intercepted.abort();
          await intercepted.fulfill({
            headers: { "Access-Control-Allow-Origin": "*" },
            json: { moves: [
              { uci: "f1c4", white: 20, draws: 20, black: 60 },
              { uci: "d2d3", white: 5, draws: 0, black: 0 },
            ] },
          });
        });
        await page.route("**/api/openings/edit", intercepted => {
          requests.edits.push(intercepted.request().postDataJSON());
          return intercepted.continue();
        });
        try {
          await page.goto(origin);
          await button(page, "Openings").click();
          await button(page, "Browse moves in Context qualification (white)").click();
          await button(page, "Edit line Context qualification").click();
          assert.deepEqual(requests, { engine: 0, similarity: 0, masters: 0, edits: [] });
          const review = page.getByRole("region", { name: "Move review" });
          await button(page, "Review 5. O-O").click();
          await Promise.race([
            castleEngineStarted.promise,
            once(AbortSignal.timeout(8000), "abort").then(() => assert.fail("Engine review did not reach the companion")),
          ]);
          const cancelled = page.waitForEvent("requestfailed", {
            predicate: request => request.url().endsWith("/api/openings/engine-moves") &&
              request.postDataJSON().fen === castleFen,
          });
          const notation = page.getByLabel("Line moves");
          const savedNotation = await notation.inputValue();
          await notation.fill(savedNotation.replace(/O-O$/, "a3"));
          assert.ok(await button(page, "Save changes").isEnabled(), "Pending engine cannot gate the edit");
          assert.equal(await review.count(), 0);
          await cancelled;
          releaseCastle.resolve();
          await castleClosed.promise;
          await notation.fill(savedNotation);
          await button(page, "Review 5. O-O").click();
          await button(review, "Load Masters games").click();
          await review.getByRole("row").filter({ hasText: "O-O (saved)" })
            .getByText("100 · 50.0% / 40.0% / 10.0%", { exact: true }).waitFor();
          await page.getByLabel("Board position").selectOption({ label: "After 2... Nc6" });
          assert.equal(await review.count(), 0);
          await button(page, "Review 3. d3").click();
          await review.getByRole("heading", { name: "Review 3. d3" }).waitFor();
          await sameBoard(page, reviewBoard);
          await button(review, "Load Masters games").click();
          await button(review, "Retry Masters games").click();
          await review.getByText("100 · 20.0% / 20.0% / 60.0%", { exact: true }).waitFor();
          await review.getByText("5 · 100.0% / 0.0% / 0.0%", { exact: true }).waitFor();
          assert.equal(await button(review, "Preview Bc4 instead").count(), 0);
          const savedRow = review.getByRole("row").filter({ hasText: "d3 (saved)" });
          assert.equal(await savedRow.getByRole("cell").nth(1).textContent(), "—",
            "The position under review cannot count as evidence from another saved position");
          heldEngine.resolve();
          await review.getByText("Suggested move · Bc4").waitFor();
          await review.getByRole("row").filter({ hasText: "Bc4 (suggested)" }).getByText("+0.60", { exact: true }).waitFor();
          assert.deepEqual(requests, { engine: 1, similarity: 1, masters: 2, edits: [] });
          await button(review, "Preview Bc4 instead").click();
          assert.equal(await page.getByLabel("Line moves").inputValue(), "1. e4 e5 2. Nf3 Nc6 3. Bc4");
          assert.deepEqual(requests.edits, []);
          await button(page, "Save changes").click();
          await page.getByText("Context qualification saved.", { exact: true }).waitFor();
          const rows = await api(bookPath + "/lines");
          assert.deepEqual(rows.find(line => line.name === original.name).route.moves, [...route.slice(0, 4), "f1c4"]);
          assert.deepEqual(rows.find(line => line.name === "Petrov Bishop Setup").route.moves, sibling);
          assert.equal(requests.edits.length, 1);
          assert.equal(requests.edits[0].line_id, original.id);
          assert.equal(requests.edits[0].kind, "replace_reply");
          assert.deepEqual(snapshot(database), initial);
          assert.deepEqual(faults, []);
          assert.deepEqual(await api("openings/engine-moves", { fen }), {
            status: "ranked", first_moves: ["f1c4", "f1b5"],
          });
        } finally {
          releaseCastle.resolve();
          heldEngine.resolve();
          await new Promise(resolve => companion.close(resolve));
        }
        return;
      }
      if (blackLabelCases[name]) {
        const [expected] = blackLabelCases[name];
        const labelPath = "**/api/study/opening-label?*";
        let fallbackReads = 0;
        await context.route(labelPath, request => {
          fallbackReads += 1;
          return request.fulfill({ status: 503, json: { code: "view_unavailable" } });
        });
        await context.addInitScript(() => {
          const observer = new MutationObserver(() => {
            const reveal = [...document.querySelectorAll("button")]
              .find(button => button.textContent === "Reveal answer" && !button.disabled);
            const heading = document.querySelector(".opening-repertoire-heading");
            if (reveal && heading) {
              window.firstOpeningInput = heading.textContent;
              observer.disconnect();
            }
          });
          observer.observe(document, { subtree: true, childList: true, characterData: true, attributes: true });
        });
        async function assertReadyName(label) {
          await page.waitForFunction(() => window.firstOpeningInput !== undefined);
          assert.equal(await page.evaluate(() => window.firstOpeningInput), label,
            "The correct issued repertoire is visible by the first enabled input");
          await page.getByText("Play as Black", { exact: true }).waitFor();
        }
        await page.goto(origin);
        await assertReadyName(expected);

        const issued = await api("study");
        assert.equal(issued.opening.repertoire_label, expected);
        const staleLabel = new URLSearchParams({ dataset: issued.dataset, run: issued.opening.run + 1 });
        assert.equal(await api("study/opening-label?" + staleLabel), null);
        // The accepting rename refreshes the addressed retained name without
        // any movement or change to the run.
        const rename = (revision, name) =>
          api(bookPath, { dataset: issued.dataset, request: randomUUID().replaceAll("-", ""), revision, name });
        const renamed = "Renamed " + expected;
        assert.deepEqual(await rename(0, renamed), { status: "saved", name: renamed, revision: 1 });
        await page.reload();
        await assertReadyName(renamed);
        assert.deepEqual(await rename(1, expected), { status: "saved", name: expected, revision: 2 });
        await page.reload();
        await assertReadyName(expected);
        assert.equal(fallbackReads, 0, "An issued name must not be fetched a second time");
        assert.deepEqual(await api("study"), issued);

        // Failing optional Catalog text cannot stop a stored issued view.
        sqlite(database, `
con.execute("""UPDATE repertoire_choices SET example_line=CAST(X'80' AS TEXT)
              WHERE (repertoire_id,color)=(SELECT repertoire_id,color FROM cards WHERE id=?)""",(v,))
assert con.execute('SELECT changes()').fetchone()[0]==1
print('null')`, seed.targets[0]);
        await page.reload();
        await assertReadyName(expected);
        assert.deepEqual(await api("study"), issued);
        assert.equal(fallbackReads, 0, "Poisoned Catalog text cannot affect the issued name");

        // Missing issued text may consult the independently failing fallback.
        sqlite(database, `
con.execute("UPDATE opening_session_run SET issued_repertoire_label=CAST(X'80' AS TEXT) WHERE id=?",(v,))
assert con.execute('SELECT changes()').fetchone()[0]==1
print('null')`, issued.opening.run);
        const unavailable = page.waitForResponse(response =>
          response.url().includes("/api/study/opening-label?") && response.status() === 503, { timeout: 5000 });
        await Promise.all([page.reload(), unavailable]);
        await assertReadyName("Opening line");
        assert.equal(fallbackReads, 1);
        const withoutLabel = structuredClone(issued);
        delete withoutLabel.opening.repertoire_label;
        assert.deepEqual(await api("study"), withoutLabel);
        assert.deepEqual(snapshot(database), initial, "Loading a heading cannot grade or accept an opening move");
        assert.deepEqual(commands, []);
        assert.deepEqual(forbidden, []);
        assert.deepEqual(wrongViews, []);
        assert.deepEqual(faults, []);
        return;
      }
      if (name === "edit-line-shared") {
        const original = (await api(bookPath + "/lines")).find(line => line.name === "Transposed line");
        const posts = [];
        let checks = 0;
        const firstCheck = Promise.withResolvers();
        const stopHolding = Promise.withResolvers();
        await context.route("**/api/openings/edit", async intercepted => {
          posts.push(intercepted.request().postDataJSON());
          await intercepted.continue();
        });
        await context.route("**/api/openings/edit/status?*", async intercepted => {
          if (++checks !== 1) return intercepted.continue();
          firstCheck.resolve();
          await stopHolding.promise;
          await intercepted.abort().catch(() => {});
        });
        await page.goto(origin);
        await button(page, "Openings").click();
        await button(page, "Browse moves in Context qualification (white)").click();
        await button(page, "Edit line Transposed line").click();
        // Both trailing moves remain legal after d3. An explicit replacement
        // still discards them along with the older continuation.
        const notation = page.getByLabel("Line moves");
        const prefix = "1. e4 Nc6 2. Nf3 e5 3. Bc4 Bc5 4. ";
        const savedNotation = await notation.inputValue();
        assert.ok(savedNotation.startsWith(prefix + "c3 "));
        const suffix = savedNotation.slice(prefix.length + "c3".length);
        await notation.focus();
        await notation.evaluate((input, start) => input.setSelectionRange(start, start + 2), prefix.length);
        await notation.pressSequentially("d");
        assert.equal(await notation.inputValue(), prefix + "d" + suffix, "Partial notation stays editable");
        assert.ok(await button(page, "Save changes").isDisabled());
        await notation.pressSequentially("3");
        assert.equal(await notation.inputValue(), prefix + "d3", "An inline edit removes the old suffix");
        await notation.fill(prefix + "d3 d6 5. Nc3");
        await page.getByText("Every saved line that uses this reply will end after d3.", { exact: true }).waitFor();
        assert.equal(await notation.inputValue(), prefix + "d3", "The textarea ends at the replacement before Save");
        const admission = page.waitForResponse(response => response.url().endsWith("/api/openings/edit")
          && response.request().method() === "POST");
        await button(page, "Save changes").click();
        assert.equal((await admission).status(), 202);
        await firstCheck.promise;
        assert.deepEqual(posts, [{ kind: "replace_reply", dataset: original.dataset, line_id: original.id,
          revision: original.revision, ply: 6, movement: "d2d3", request: posts[0].request }]);
        assert.match(posts[0].request, /^[a-f0-9-]{36}$/);
        await page.getByText("Saving the repertoire…", { exact: true }).waitFor();
        await button(page, "Settings").click();
        stopHolding.resolve();
        await pause(1100);
        assert.equal(checks, 1, "Leaving the editor stops read polling");
        await page.reload();
        const unavailable = page.waitForResponse(response => response.url().endsWith("/api/context") && response.status() === 503);
        await page.route("**/api/context", intercepted => intercepted.fulfill({ status: 503,
          json: { code: "view_unavailable", error: "This view is temporarily unavailable." } }), { times: 1 });
        await button(page, "Openings").click();
        await unavailable;
        await page.getByText("Transposed line saved.", { exact: true }).waitFor();
        assert.equal(posts.length, 1, "Known admission recovers by status across reload");
        assert.equal(await page.evaluate(key => localStorage.getItem(key), "tempo-line-edit:" + original.dataset), null);
        await assertSharedEdit(api, database, bookPath, "d2d3");
        assert.deepEqual(faults, []);
        return;
      }
      if (name === "repertoire-library") {
        const [white] = await api("openings/repertoires");
        const sibling = await api("openings", {
          name: "Two Knights", color: "white", route: { fen: "", moves: knights },
          destination: { kind: "existing", repertoire_id: white.id },
        });
        const black = await api("openings", {
          name: "Black repertoire", color: "black", route: { fen: "", moves: fantasy.slice(0, 2) },
        });
        const scoped = "openings/repertoires/" + encodeURIComponent(white.id) + "/white";
        const savedLines = (await api(scoped + "/lines")).map(({ repertoire_example, ...line }) => line);
        const before = snapshot(database);
        await page.goto(origin);
        await button(page, "Openings").click();
        await button(page, "Rename Context qualification (white)").click();
        await page.getByLabel("Repertoire name").fill("Italian repertoire");
        const booksTable = page.getByRole("table", { name: "Repertoires", exact: true });
        await button(booksTable, "Repertoire").focus();
        await button(booksTable, "Repertoire").press("Enter");
        assert.deepEqual(await booksTable.locator("tbody td:first-child").allTextContents(),
          ["Black repertoire", "Context qualification"]);
        assert.equal(await page.getByLabel("Repertoire name").inputValue(), "Italian repertoire");
        const delivered = [];
        await page.route("**/api/" + scoped, async intercepted => {
          if (intercepted.request().method() !== "POST") return intercepted.continue();
          delivered.push(intercepted.request().postDataJSON());
          const response = await intercepted.fetch();
          assert.equal((await response.json()).status, "saved");
          if (delivered.length === 1) await intercepted.abort("failed");
          else await intercepted.fulfill({ response });
        });
        await button(page, "Save name").click();
        await page.getByRole("alert").waitFor();
        assert.equal((await api(scoped)).example_line, "Italian repertoire");
        const intervening = await api(scoped, { ...delivered[0], request: "a".repeat(32),
          revision: 1, name: white.example_line });
        assert.deepEqual(intervening, { status: "saved", name: white.example_line, revision: 2 });
        await page.reload();
        await button(page, "Openings").click();
        await button(page, "Retry rename").waitFor();
        const nameReads = [];
        page.on("request", request => {
          if (request.url().endsWith("/api/" + scoped) && request.method() === "GET") nameReads.push(request.url());
        });
        await page.evaluate(() => {
          Object.defineProperty(document, "hidden", { configurable: true, value: true });
          document.dispatchEvent(new Event("visibilitychange"));
        });
        const refresh = page.waitForResponse(response =>
          response.url().endsWith("/api/" + scoped) && response.request().method() === "GET");
        await button(page, "Retry rename").click();
        await page.getByText("Rename confirmed for “Italian repertoire”.").waitFor();
        assert.deepEqual(nameReads, [], "A recovered rename settles while hidden without refreshing the name");
        await page.evaluate(() => {
          delete document.hidden;
          document.dispatchEvent(new Event("visibilitychange"));
        });
        assert.equal((await (await refresh).json()).example_line, white.example_line);
        assert.equal(delivered.length, 2);
        assert.deepEqual(delivered[0], delivered[1]);
        assert.equal((await api(scoped)).example_line, white.example_line);
        const stale = await api(scoped, { ...delivered[0], request: "b".repeat(32), name: "Stale change" });
        assert.deepEqual(stale, { status: "changed", name: white.example_line, revision: 2 });
        assert.equal((await api(scoped, { ...delivered[0], dataset: "different" })).status, "unavailable");
        await page.unroute("**/api/" + scoped);
        await button(page, "Rename Context qualification (white)").click();
        await page.getByLabel("Repertoire name").fill("Italian repertoire");
        await button(page, "Save name").click();
        await button(page, "Browse moves in Italian repertoire (white)").waitFor();
        assert.equal((await api(scoped)).name_revision, 3);
        const blackPath = "openings/repertoires/" + encodeURIComponent(black.id) + "/black";
        assert.equal((await api(blackPath)).example_line, "Black repertoire");
        await button(page, "Browse moves in Italian repertoire (white)").click();
        await button(page, "Add a line").click();
        await page.getByLabel("Line name (required)").fill("Draft for White");
        const lookups = [];
        await page.route("**/api/openings/similar-moves", async request => {
          const body = request.request().postDataJSON();
          assert.deepEqual(body, { fen: new Chess().fen(), repertoire_id: white.id, color: "white" });
          lookups.push("similar");
          await request.fulfill({ json: { status: "ranked", coverage: { kind: "saved", first_move: "e2e4" },
            moves: [{ first_move: "e2e4", san: "e4", distance: 9 }, { first_move: "d2d4", san: "d4", distance: 2 }] } });
        });
        await page.route("**/api/openings/engine-moves", async request => {
          assert.deepEqual(request.request().postDataJSON(), { fen: new Chess().fen() });
          lookups.push("engine");
          await request.fulfill({ json: { status: "ranked", first_moves: ["e2e4", "d2d4"] } });
        });
        await button(page, "Find similar moves").click();
        const familiar = page.getByRole("table", { name: "Familiar moves" });
        const recommended = familiar.getByRole("button", { name: "e4 (saved)", pressed: true });
        await recommended.waitFor();
        await button(familiar, "Similarity distance").click();
        assert.deepEqual(await familiar.locator("tbody td:nth-child(2)").allTextContents(), ["2", "9"]);
        assert.equal(await recommended.count(), 1);
        assert.deepEqual([...lookups].sort(), ["engine", "similar"]);
        await button(familiar, "d4").click();
        await button(page, "Use move").click();
        await sameBoard(page, position(["d2d4"]));
        await page.getByText("Start from PGN or FEN", { exact: true }).click();
        const source = page.getByLabel("Opening PGN or FEN");
        await source.fill("1. Nf3 d5 *");
        await button(page, "All repertoires").click();
        await button(page, "Browse moves in Black repertoire (black)").click();
        await button(page, "Black repertoire").click();
        await button(page, "Next move").click();
        await page.getByText("Position 1 of 2", { exact: true }).waitFor();
        assert.equal(await page.getByText("Start from PGN or FEN", { exact: true }).count(), 0,
          "Replay must never expose the parked draft's source controls");
        assert.equal(await source.count(), 0);
        await button(page, "Resume line draft").click();
        assert.equal(await page.getByLabel("Line name (required)").inputValue(), "Draft for White");
        assert.equal(await page.getByRole("combobox", { name: /^Repertoire/ }).inputValue(), white.id + "/white");
        await sameBoard(page, position(["d2d4"]));
        if (!await source.isVisible()) await page.getByText("Start from PGN or FEN", { exact: true }).click();
        assert.equal(await source.inputValue(), "1. Nf3 d5 *");
        await button(page, "Discard line draft").click();
        await button(page, "Black repertoire").click();
        await button(page, "Branch here").click();
        await page.getByText("Start from PGN or FEN", { exact: true }).click();
        assert.equal(await source.inputValue(), "", "A new branch must not inherit source text from a discarded draft");
        await button(page, "Discard line draft").click();
        assert.deepEqual((await api(scoped + "/lines")).map(({ repertoire_example, ...line }) => line), savedLines);
        await page.reload();
        await button(page, "Openings").click();
        // The unrelated route has no route fields. The global page cannot decode it.
        sqlite(database, `con.execute("UPDATE openings SET canonical_route='{}' WHERE id=?",v)
print('null')`, [black.id]);
        await button(page, "Browse moves in Italian repertoire (white)").click();
        const linesTable = page.getByRole("table", { name: "Saved repertoire lines" });
        await button(linesTable, "Context qualification").waitFor();
        await button(linesTable, "Line name").click();
        await button(linesTable, "Line name").click();
        assert.deepEqual(await linesTable.locator("tbody td:first-child").allTextContents(),
          ["Two Knights", "Context qualification"]);
        await button(linesTable, "Context qualification").click();
        await button(page, "Next move").click();
        await page.getByText("Position 1 of " + route.length, { exact: true }).waitFor();
        if (mobile) await button(page, "Back to saved lines").click();
        await button(page, "Two Knights").click();
        await button(page, "d3").click();
        await page.getByText("Position 7 of " + knights.length, { exact: true }).waitFor();
        assert.equal((await api(scoped + "/lines?after=" + encodeURIComponent(savedLines[0].id)))[0].id, savedLines[1].id);
        assert.ok(savedLines.some(line => line.id === sibling.id));
        assert.deepEqual(new Set(forbidden.filter(endpoint => endpoint.endsWith("/lines"))),
          new Set(["/api/" + scoped + "/lines", "/api/" + blackPath + "/lines"]));
        assert.ok(!forbidden.includes("/api/openings"));
        assert.deepEqual(commands, []);
        assert.deepEqual(snapshot(database), before);

        sqlite(database, `con.execute("UPDATE openings SET canonical_route=route WHERE id=?",v)
print('null')`, [black.id]);
        if (mobile) await button(page, "Back to saved lines").click();
        else {
          await button(page, "All repertoires").click();
          await button(page, "Browse moves in Italian repertoire (white)").click();
        }
        async function authorDraft(lineName, pgn) {
          await button(page, "Add a line").click();
          await page.getByLabel("Line name (required)").fill(lineName);
          await page.getByText("Start from PGN or FEN", { exact: true }).click();
          await page.getByLabel("Opening PGN or FEN").fill(pgn);
          await button(page, "Use these moves as the line").click();
        }
        await authorDraft("Saved in White while browsing Black", "1. e4 c6 2. d4 *");
        await button(page, "All repertoires").click();
        await button(page, "Browse moves in Black repertoire (black)").click();
        await button(page, "Black repertoire").waitFor();
        await button(page, "Resume line draft").click();
        assert.equal(await page.getByRole("combobox", { name: /^Repertoire/ }).inputValue(), white.id + "/white");
        const lineReads = [];
        page.on("request", request => {
          const pathname = new URL(request.url()).pathname;
          if (pathname.endsWith("/lines")) lineReads.push(pathname);
        });
        await button(page, "Add line").click();
        await page.getByText("Line is in your repertoire. New responses enter the next daily queue.").waitFor();
        assert.ok((await api(scoped + "/lines")).some(line => line.name === "Saved in White while browsing Black"));
        assert.deepEqual(lineReads, [], "Saving to the parked draft's destination must not reload another repertoire");
        await button(page, "Discard line draft").click();
        await button(page, "All repertoires").click();
        await button(page, "Browse moves in Italian repertoire (white)").click();
        await button(page, "Saved in White while browsing Black").waitFor();
        await authorDraft("Saved in the visible White repertoire", "1. e4 e6 2. d4 *");
        const beforeSaveReads = lineReads.length;
        await button(page, "Add line").click();
        await button(page, "Saved in the visible White repertoire").waitFor();
        assert.deepEqual(lineReads.slice(beforeSaveReads), ["/api/" + scoped + "/lines"],
          "Saving into the selected destination refreshes its addressed line list once");
        await button(page, "Discard line draft").click();

        sqlite(database, `con.execute("UPDATE openings SET archived=1 WHERE id=?",v)
print('null')`, [white.id]);
        await button(page, "All repertoires").click();
        await button(page, "Browse moves in Italian repertoire (white)").click();
        await button(page, "Saved in the visible White repertoire").waitFor();
        await authorDraft("Context qualification", position(route).pgn());
        await page.getByRole("combobox", { name: /^Repertoire/ }).selectOption("new");
        const beforeReactivateReads = lineReads.length;
        const reactivated = page.waitForResponse(response =>
          response.request().method() === "POST" && response.url().endsWith("/api/openings"));
        await button(page, "Save opening").click();
        assert.deepEqual(await (await reactivated).json(),
          { id: white.id, repertoire: { id: white.id, color: "white" } });
        await button(page, "Context qualification").waitFor();
        assert.deepEqual(lineReads.slice(beforeReactivateReads), ["/api/" + scoped + "/lines"],
          "Explicit New can reactivate a root in the selected repertoire");
        await button(page, "Discard line draft").click();

        await button(page, "All repertoires").click();
        await button(page, "Create a line").click();
        await move(page, "d2d4", mobile);
        await page.getByLabel("Opening name (required)").fill("New repertoire during rename");
        await button(page, "Rename Italian repertoire (white)").click();
        await page.getByLabel("Repertoire name").fill("Current Italian name");
        const pageCaptured = Promise.withResolvers();
        const releasePage = Promise.withResolvers();
        await page.route("**/api/openings/repertoires", async request => {
          const response = await request.fetch();
          const rows = await response.json();
          pageCaptured.resolve(rows);
          await releasePage.promise;
          await request.fulfill({ response });
        }, { times: 1 });
        await button(page, "Save opening").click();
        const captureTimeout = setTimeout(() =>
          pageCaptured.reject(Error("The post-save repertoire page did not start")), 8000);
        try {
          const olderPage = await pageCaptured.promise;
          assert.equal(olderPage.find(entry => entry.id === white.id).name_revision, 3);
          await button(page, "Save name").click();
          await page.getByText("Repertoire renamed to “Current Italian name”.").waitFor();
        } finally {
          clearTimeout(captureTimeout);
          releasePage.resolve();
        }
        await button(page, "Browse moves in New repertoire during rename (white)").waitFor();
        assert.equal(await button(page, "Browse moves in Current Italian name (white)").count(), 1,
          "The earlier repertoire page must not overwrite an accepted rename");
        assert.equal((await api(scoped)).name_revision, 4);

        const accepted = Promise.withResolvers();
        const releaseRename = Promise.withResolvers();
        const holdRename = async request => {
          if (request.request().method() !== "POST") return request.continue();
          const response = await request.fetch();
          accepted.resolve(await response.json());
          await releaseRename.promise;
          await request.fulfill({ response });
        };
        await page.route("**/api/" + scoped, holdRename);
        await button(page, "Rename Current Italian name (white)").click();
        await page.getByLabel("Repertoire name").fill("Renamed while browsing");
        const returned = page.waitForResponse(response =>
          response.request().method() === "POST" && response.url().endsWith("/api/" + scoped));
        await button(page, "Save name").click();
        const renameTimeout = setTimeout(() => accepted.reject(Error("The held rename did not reach the writer")), 8000);
        try {
          assert.deepEqual(await accepted.promise, { status: "saved", name: "Renamed while browsing", revision: 5 });
          const sameBook = button(page, "Browse moves in Current Italian name (white)");
          assert.equal(await sameBook.count(), 1, "A pending rename must leave its own repertoire available to browse");
          assert.ok(await sameBook.isEnabled());
          await sameBook.click();
          await button(page, "Context qualification").click();
          await button(page, "Next move").click();
          await page.getByText("Position 1 of " + route.length, { exact: true }).waitFor();
          await button(page, "All repertoires").click();
          const otherBook = button(page, "Browse moves in New repertoire during rename (white)");
          assert.ok(await otherBook.isEnabled(), "A pending rename must allow browsing another repertoire");
          await otherBook.click();
          await button(page, "New repertoire during rename").click();
          await button(page, "Next move").click();
          await page.getByText("Position 1 of 1", { exact: true }).waitFor();
          await button(page, "All repertoires").click();
          await button(page, "Browse moves in New repertoire during rename (white)").click();
        } finally {
          clearTimeout(renameTimeout);
          releaseRename.resolve();
        }
        await returned;
        await page.getByText("Rename confirmation pending for “Renamed while browsing”.").waitFor({ state: "hidden" });
        assert.equal(await page.getByText("Repertoire renamed to “Renamed while browsing”.").count(), 0);
        assert.equal((await api(scoped)).name_revision, 5);
        await page.unroute("**/api/" + scoped, holdRename);

        const journals = [
          ["tempo-repertoire-rename:" + delivered[0].dataset, "{"],
          ["tempo-line-edit:" + delivered[0].dataset, JSON.stringify({ name: "Missing command" })],
        ];
        await page.evaluate(([key, value]) => localStorage.setItem(key, value), journals[1]);
        await page.reload();
        await button(page, "Openings").click();
        await page.getByText("Saved line edit recovery is unavailable.").waitFor();
        const renamePosts = [];
        page.on("request", request => {
          if (request.method() === "POST" && request.url().endsWith("/api/" + scoped)) {
            renamePosts.push(request.postDataJSON());
          }
        });
        await failJournalCleanup(page, journals[0][0]);
        await button(page, "Rename Renamed while browsing (white)").click();
        await page.getByLabel("Repertoire name").fill("Replayed Italian name");
        await button(page, "Save name").click();
        await page.getByText("Repertoire renamed to “Replayed Italian name”.").waitFor();
        await button(page, "Retry rename cleanup").waitFor();
        assert.equal((await api(scoped)).name_revision, 6,
          "Neither line edit recovery nor journal cleanup can block a rename acceptance");
        assert.equal(renamePosts.length, 1);
        const pendingName = await page.evaluate(key => localStorage.getItem(key), journals[0][0]);
        assert.equal(pendingName, JSON.stringify({ id: white.id, color: "white", command: renamePosts[0] }));
        await button(page, "Retry rename cleanup").click();
        await button(page, "Retry rename cleanup").waitFor();
        assert.equal(await page.evaluate(key => localStorage.getItem(key), journals[0][0]), pendingName);
        await allowJournalCleanup(page);
        await button(page, "Retry rename cleanup").click();
        await page.waitForFunction(key => localStorage.getItem(key) === null, journals[0][0]);
        await button(page, "Retry rename cleanup").waitFor({ state: "hidden" });
        assert.equal(renamePosts.length, 1, "Local cleanup never redispatches an accepted rename");

        const unicodeName = "a".repeat(158) + "😀😀";
        await button(page, "Rename Replayed Italian name (white)").click();
        const nameInput = page.getByLabel("Repertoire name");
        await nameInput.fill(unicodeName + "a");
        await page.getByText("Enter a name of 1–160 characters.").waitFor();
        assert.ok(await button(page, "Save name").isDisabled());
        await nameInput.fill(" " + unicodeName + " ");
        assert.ok(await button(page, "Save name").isEnabled());
        await button(page, "Save name").click();
        await button(page, "Browse moves in " + unicodeName + " (white)").waitFor();
        assert.equal((await api(scoped)).example_line, unicodeName);
        assert.equal(renamePosts.length, 2);
        await page.waitForFunction(key => localStorage.getItem(key) === null, journals[0][0]);
        await page.evaluate(([key, value]) => localStorage.setItem(key, value), journals[0]);
        await page.reload();
        await button(page, "Openings").click();
        await page.getByText("Repertoire rename recovery is unavailable.").waitFor();
        await page.getByText("Saved line edit recovery is unavailable.").waitFor();
        await button(page, "Check rename recovery again").click();
        await button(page, "Check line edit recovery again").click();
        assert.ok(await button(page, "Rename " + unicodeName + " (white)").isDisabled());
        await button(page, "Browse moves in " + unicodeName + " (white)").click();
        await button(page, "Context qualification").click();
        await button(page, "Next move").click();
        await page.getByText("Position 1 of " + route.length, { exact: true }).waitFor();
        assert.ok(await button(page, "Edit line Context qualification").isDisabled());
        assert.deepEqual(await page.evaluate(entries => entries.map(([key]) => localStorage.getItem(key)), journals),
          journals.map(([, value]) => value), "Both original recovery entries remain intact");
        const puzzleReads = [];
        const puzzles = Array.from({ length: 100 }, (_, index) => ({
          id: "puzzle-" + String(index).padStart(3, "0"),
          name: "Puzzle " + String(99 - index).padStart(3, "0"),
          route: { fen: new Chess().fen(), moves: ["e2e4"] },
        }));
        await page.route(url => url.pathname === "/api/tactics", async intercepted => {
          const after = new URL(intercepted.request().url()).searchParams.get("after");
          puzzleReads.push(after);
          if (!after) return intercepted.fulfill({ json: puzzles });
          assert.equal(after, puzzles.at(-1).id);
          if (puzzleReads.length === 2) return intercepted.fulfill({ status: 503,
            json: { code: "view_unavailable", error: "Puzzle page unavailable." } });
          await intercepted.fulfill({ json: [{ id: "puzzle-next", name: "Appended puzzle",
            route: { fen: new Chess().fen(), moves: ["d2d4"] } }] });
        });
        await button(page, "Tactics").click();
        await button(page, "Puzzle library").click();
        const puzzleTable = page.getByRole("table", { name: "Saved puzzles" });
        const puzzlePages = page.getByRole("navigation", { name: "Saved puzzles pages" });
        await button(puzzleTable, "Puzzle 099").waitFor();
        assert.equal(await puzzleTable.locator("tbody tr").count(), 20);
        await button(puzzleTable, "Puzzle name").click();
        await button(puzzlePages, "Next").click();
        await button(puzzleTable, "Puzzle 020").waitFor();
        assert.deepEqual(puzzleReads, [null]);
        await button(page, "Load more").click();
        await page.getByText("Puzzle page unavailable.").waitFor();
        assert.equal(await button(puzzleTable, "Puzzle 020").count(), 1);
        await button(page, "Retry list").click();
        await puzzlePages.getByText("Page 2 of 6").waitFor();
        await button(puzzlePages, "Previous").click();
        await button(puzzleTable, "Appended puzzle").click();
        await button(page, "Next move").click();
        await sameBoard(page, position(["d2d4"]));
        assert.deepEqual(puzzleReads, [null, "puzzle-099", "puzzle-099"]);
        assert.deepEqual(faults, []);
        return;
      }
      if (name === "edit-line") {
        const [repertoire] = await api("openings/repertoires");
        const companion = await api("openings", {
          name: "Edit replay companion", color: "black", route: { fen: "", moves: fantasy.slice(0, 2) },
        });
        const companionPath = "/api/openings/repertoires/" + encodeURIComponent(companion.id) + "/black/lines";
        const path = "**/api/openings/repertoires/" + encodeURIComponent(repertoire.id) + "/white/lines";
        // A failed optional preview for a sibling must leave this line editable.
        await page.route(path, async intercepted => {
          const response = await intercepted.fetch();
          const rows = await response.json();
          await intercepted.fulfill({ json: [...rows, { ...rows[0], id: "other", name: "Other line",
            route: { fen: "invalid preview", moves: [] } }] });
        });
        await page.goto(origin);
        await button(page, "Openings").click();
        await button(page, "Browse moves in Context qualification (white)").click();
        await page.getByText("Move preview unavailable").waitFor();
        await button(page, "Edit line Context qualification").click();
        const notation = page.getByLabel("Line moves");
        const before = await notation.inputValue();
        await notation.fill(before + " Qz9");
        assert.ok(await button(page, "Save changes").isDisabled());
        await button(page, "Cancel").click();
        assert.deepEqual((await api(bookPath + "/lines"))[0].route.moves, route);

        await button(page, "Edit line Context qualification").click();
        await notation.fill(before + " d6");
        const edits = [];
        const editAccepted = Promise.withResolvers();
        const releaseEdit = Promise.withResolvers();
        await context.route("**/api/openings/edit", async intercepted => {
          edits.push(intercepted.request().postDataJSON());
          if (edits.length === 2) {
            // Deliver the identical retry to a second service with its own dataset.
            await fixture("other-dataset", false, async ({ origin: other }) => {
              const response = await intercepted.fetch({ url: other + "/api/openings/edit",
                headers: { ...intercepted.request().headers(), origin: other } });
              assert.equal((await response.json()).code, "other_opening_dataset");
              await intercepted.fulfill({ response });
            });
            return;
          }
          if (edits.length === 3) {
            const response = await intercepted.fetch();
            assert.ok(response.ok());
            editAccepted.resolve(await response.json());
            await releaseEdit.promise;
            return intercepted.fulfill({ response });
          }
          if (edits.length > 3 && edits.length !== 5) return intercepted.continue();
          assert.ok((await intercepted.fetch()).ok());
          await intercepted.abort("failed");
        });
        await button(page, "Save changes").click();
        await button(page, "Retry save").waitFor();
        await page.close();
        // The command is recoverable even when its line is off the visible list.
        await context.route(path, route => route.fulfill({ json: [] }));
        page = await context.newPage();
        await page.goto(origin);
        await button(page, "Openings").click();
        const wrongDataset = page.waitForResponse(r => r.url().endsWith("/api/openings/edit"));
        await button(page, "Retry save").click();
        assert.equal((await wrongDataset).status(), 409);
        await page.getByRole("alert").waitFor();
        assert.deepEqual(await page.evaluate(key => JSON.parse(localStorage.getItem(key))?.command,
          "tempo-line-edit:" + edits[0].dataset), edits[0]);
        const editKey = "tempo-line-edit:" + edits[0].dataset;
        const retainedBytes = await page.evaluate(key => localStorage.getItem(key), editKey);
        await failJournalCleanup(page, editKey);
        const companionReads = [];
        page.on("request", request => {
          if (new URL(request.url()).pathname === companionPath) companionReads.push(request.url());
        });
        await button(page, "Retry save").click();
        const editTimeout = setTimeout(() => editAccepted.reject(Error("The held edit receipt did not arrive")), 8000);
        try {
          assert.ok((await editAccepted.promise).id);
          await button(page, "Browse moves in Edit replay companion (black)").click();
          await button(page, "Edit replay companion").click();
          await button(page, "Next move").click();
          await page.getByText("Position 1 of 2", { exact: true }).waitFor();
        } finally {
          clearTimeout(editTimeout);
          releaseEdit.resolve();
        }
        await page.getByText("Context qualification saved.", { exact: true }).waitFor();
        assert.equal(await page.getByText("Position 1 of 2", { exact: true }).count(), 1,
          "A late line edit receipt must leave an unrelated replay open");
        assert.equal(companionReads.length, 1, "A late line edit receipt must not refresh another repertoire");
        await button(page, "Retry line edit cleanup").waitFor();
        assert.equal(await page.evaluate(key => localStorage.getItem(key), editKey), retainedBytes);
        assert.equal(edits.length, 3);
        await allowJournalCleanup(page);
        await button(page, "Retry line edit cleanup").click();
        await page.waitForFunction(key => localStorage.getItem(key) === null, editKey);
        await button(page, "Retry line edit cleanup").waitFor({ state: "hidden" });
        assert.equal(edits.length, 3, "Local cleanup never redispatches an accepted line edit");
        assert.deepEqual(edits[0], edits[2]);
        assert.deepEqual(edits[0], edits[1]);
        await context.unroute(path);
        await page.reload();
        await button(page, "Openings").click();
        await button(page, "Browse moves in Context qualification (white)").click();
        await button(page, "Edit line Context qualification").click();
        assert.match(await page.getByLabel("Line moves").inputValue(), /d6$/);
        const saved = await api(bookPath + "/lines");
        assert.equal(saved.length, 1);
        assert.deepEqual(saved[0].route.moves, [...route, "d7d6"]);
        await page.getByLabel("Board position").selectOption("4");
        await move(page, "f1b5", false);
        await page.getByRole("option", { name: "After 3. Bb5", exact: true }).waitFor({ state: "attached" });
        assert.equal(await page.getByLabel("Line moves").inputValue(), "1. e4 e5 2. Nf3 Nc6 3. Bb5");
        await failJournalCleanup(page, editKey);
        await button(page, "Save changes").click();
        await page.getByText("Context qualification saved.", { exact: true }).waitFor();
        await button(page, "Retry line edit cleanup").waitFor();
        assert.deepEqual((await api(bookPath + "/lines"))[0].route.moves, [...route.slice(0, 4), "f1b5"]);
        assert.equal(edits.length, 4);
        assert.equal(await page.evaluate(key => JSON.parse(localStorage.getItem(key))?.command.revision, editKey),
          edits[3].revision);
        await allowJournalCleanup(page);
        await button(page, "Retry line edit cleanup").click();
        await page.waitForFunction(key => localStorage.getItem(key) === null, editKey);
        await button(page, "Retry line edit cleanup").waitFor({ state: "hidden" });
        assert.equal(edits.length, 4);

        // Hold a real predecessor page across recovery of an accepted edit.
        // There are no A rows rendered when the retry's receipt arrives.
        const formerPage = await api(bookPath + "/lines");
        await button(page, "Edit line Context qualification").click();
        await page.getByLabel("Line moves").fill("1. e4 e5 2. Nf3 Nc6 3. Bb5 a6");
        await button(page, "Save changes").click();
        await button(page, "Retry save").waitFor();
        const heldPage = Promise.withResolvers();
        const releaseHeldPage = Promise.withResolvers();
        await context.route(path, async intercepted => {
          heldPage.resolve();
          await releaseHeldPage.promise;
          await intercepted.fulfill({ json: formerPage });
        }, { times: 1 });
        const addressedReads = [];
        page.on("request", request => {
          if (new URL(request.url()).pathname === "/api/" + bookPath + "/lines") addressedReads.push(request.url());
        });
        await page.reload();
        await button(page, "Openings").click();
        await button(page, "Browse moves in Context qualification (white)").click();
        const holdDeadline = setTimeout(() => heldPage.reject(Error("Addressed line page did not start")), 8000);
        const recovered = page.waitForResponse(response =>
          response.request().method() === "POST" && response.url().endsWith("/api/openings/edit"));
        let addressedReceipt;
        try {
          await heldPage.promise;
          await button(page, "Retry save").click();
          addressedReceipt = await (await recovered).json();
          assert.ok(addressedReceipt.id);
          await page.getByText("Context qualification saved.", { exact: true }).waitFor();
        } finally {
          clearTimeout(holdDeadline);
          releaseHeldPage.resolve();
        }
        await button(page, "Context qualification").click();
        assert.equal(await page.getByText("Position 0 of 6", { exact: true }).count(), 1,
          "Recovering an edited line makes an older response for its repertoire ineligible");
        assert.equal(addressedReads.length, 2);
        assert.deepEqual(edits[4], edits[5]);
        assert.deepEqual(addressedReceipt.repertoire, { id: repertoire.id, color: "white" });
        const storedReceipt = () => sqlite(database, `print(con.execute(
 "SELECT reply FROM gap_save_receipt WHERE json_extract(reply,'$.id')=? AND json_extract(reply,'$.revision')=?",
 v).fetchone()[0])`, [addressedReceipt.id, addressedReceipt.revision]);
        const originalReceipt = storedReceipt();
        const { repertoire: address, ...receipt } = addressedReceipt;
        assert.deepEqual(originalReceipt, receipt, "The transport address is absent from the durable receipt format");
        assert.deepEqual(await api("openings/edit", edits[4]), addressedReceipt);
        assert.deepEqual(storedReceipt(), originalReceipt);

        // The addressed dataset can conclusively reject a competing edit.
        const current = (await api(bookPath + "/lines"))[0];
        await button(page, "Edit line").click();
        await api("openings/edit", { kind: "edit_route", dataset: current.dataset, line_id: current.id,
          revision: current.revision, moves: [...current.route.moves.slice(0, -1), "d7d6"] });
        await page.getByLabel("Line moves").fill("1. e4 e5 2. Nf3 Nc6 3. Bb5 Nf6");
        await button(page, "Save changes").click();
        await button(page, "Return to saved lines").waitFor();
        await page.waitForFunction(key => localStorage.getItem(key) === null, "tempo-line-edit:" + current.dataset);
        assert.deepEqual(faults, []);
        return;
      }
      if (studyEditCases.includes(name)) {
        const unmissed = name === "study-edit-unmissed";
        const shared = name === "study-edit-shared";
        if (name === "study-edit-untitled" || name === "study-edit-renamed") {
          await page.route(/\/api\/study(?:\/(?:next|opening-line))?$/, async intercepted => {
            const response = await intercepted.fetch();
            if (!response.ok()) return intercepted.fulfill({ response });
            const body = await response.json();
            const view = body && Object.hasOwn(body, "view") ? body.view : body;
            if (view?.activity_mode === "opening_line") {
              if (name === "study-edit-untitled") delete view.title;
              else view.title = "A different display title";
            }
            await intercepted.fulfill({ response, json: body });
          });
        }
        await page.goto(origin);
        const original = (await api(bookPath + "/lines")).find(line => line.name === "Context qualification");
        for (const ply of [0, 2, 4]) await playPrefix(page, route[ply], false);
        let failed;
        const originalPrompt = unmissed ? "Play c3" : "Your repertoire move is c3.";
        if (!unmissed) {
          await ready(page, "Your move");
          assert.equal(await button(page, "Edit repertoire move").count(), 0);
          const missed = openingResponse(page, "play");
          await move(page, "d2d3", false);
          failed = (await (await missed).json()).view;
          assert.equal(failed.opening.feedback.rating, "Again");
          const retryBefore = sqlite(database, `print(json.dumps(con.execute(
 "SELECT obligation FROM queue_pending WHERE card_id=?", (v['card'],)).fetchone()))`,
            { card: seed.targets[0] });
          assert.deepEqual(retryBefore, [failed.opening.assessment]);
        }
        await page.getByText(originalPrompt, { exact: true }).waitFor();
        assert.deepEqual(forbidden, [], "Studying a line never loads the editor's sources");
        const journalKey = "tempo-line-edit:" + original.dataset;
        if (name === "study-edit") await page.evaluate(key => localStorage.setItem(key, "{"), journalKey);
        await button(page, "Edit repertoire move").click();
        await page.getByRole("heading", { name: "Edit line", exact: true }).waitFor();
        await page.getByLabel("Line moves").waitFor();
        await sameBoard(page, position(route, 6));
        if (name === "study-edit") {
          await page.getByText("Saved line edit recovery is unavailable.").waitFor();
          await move(page, "d2d3", false);
          assert.ok(await button(page, "Save and return to Study").isDisabled());
          assert.equal(await page.evaluate(key => localStorage.getItem(key), journalKey), "{");
        }
        await button(page, "Cancel").click();
        if (name === "study-edit") await page.evaluate(key => localStorage.removeItem(key), journalKey);
        await page.getByText(originalPrompt, { exact: true }).waitFor();
        assert.deepEqual((await api(bookPath + "/lines")).find(line => line.id === original.id), original);
        await button(page, "Edit repertoire move").click();
        await page.getByLabel("Line moves").waitFor();
        await sameBoard(page, position(route, 6));
        await move(page, "d2d3", false);
        await page.getByText("Every saved line that uses this reply will end after d3.", { exact: true }).waitFor();
        assert.match(await page.getByLabel("Line moves").inputValue(), /4\. d3$/);

        if (name === "study-edit-issued") {
          await api("study/opening-line", { dataset: failed.dataset, run: failed.opening.run,
            revision: failed.opening.revision, action: { kind: "leave" } });
          const peer = await api("study/next", { dataset: failed.dataset, after: null });
          assert.notEqual(peer.opening.run, failed.opening.run);
          assert.deepEqual(sqlite(database, `print(json.dumps({
 'pending':con.execute("SELECT count(*) FROM queue_pending WHERE card_id=?", (v['card'],)).fetchone()[0],
 'issued':con.execute("SELECT count(*) FROM queue_issued WHERE card_id=?", (v['card'],)).fetchone()[0],
 'miss':con.execute("SELECT count(*) FROM opening_next_study_day WHERE card=?", (v['card'],)).fetchone()[0]
}))`, { card: seed.targets[0] }), { pending: 0, issued: 1, miss: 1 });
        }

        const { promise: responseReleased, resolve: releaseResponse } = Promise.withResolvers();
        const receivedStatus = Promise.withResolvers();
        const delayReceipt = name === "study-edit-late-receipt";
        if (delayReceipt) await page.route("**/api/openings/edit/status?*", async intercepted => {
          const response = await intercepted.fetch();
          receivedStatus.resolve();
          await responseReleased;
          await intercepted.fulfill({ response }).catch(() => {});
        });
        let verifySave;
        const saveVerified = new Promise((resolve, reject) => { verifySave = { resolve, reject }; });
        await page.route("**/api/openings/edit", async intercepted => {
          if (intercepted.request().method() !== "POST") return intercepted.continue();
          const response = await intercepted.fetch();
          try {
            assert.ok(response.ok());
            const command = intercepted.request().postDataJSON();
            assert.equal(command.kind, "replace_reply");
            assert.equal(command.dataset, original.dataset);
            assert.equal(command.revision, original.revision);
            assert.equal(command.ply, 6);
            assert.equal(command.movement, "d2d3");
            assert.match(command.request, /^[a-f0-9-]{36}$/);
            const receipt = await editReceipt(api, original.dataset, await response.json());
            assert.equal(receipt.requeued, unmissed ? 0 : 1);
            const saved = (await api(bookPath + "/lines")).find(line => line.id === receipt.id);
            if (shared) await assertSharedEdit(api, database, bookPath, "d2d3");
            else assert.deepEqual(saved.route.moves, [...route.slice(0, 6), "d2d3"]);
            assert.equal(saved.repertoire_id, original.repertoire_id);
            const state = sqlite(database, `print(json.dumps({
 'retries':con.execute("SELECT c.id,c.answers,q.obligation,q.available_after-s.selected FROM queue_pending q "
   "JOIN active_cards c ON c.id=q.card_id CROSS JOIN queue_state s").fetchall(),
 'old':con.execute("SELECT result FROM attempts WHERE id=?", (v['attempt'],)).fetchone(),
 'remaining_miss':con.execute("SELECT count(*) FROM opening_next_study_day WHERE card=?", (v['old_card'],)).fetchone()[0],
 'corrected_learning':con.execute("SELECT count(*) FROM learning JOIN active_cards c ON c.id=learning.card_id "
   "WHERE c.answers=json_array('d2d3')").fetchone()[0],
 'archived':con.execute("SELECT NOT EXISTS (SELECT 1 FROM authored_openings WHERE id=?)", (v['line'],)).fetchone()[0]
}))`, { attempt: failed?.opening.assessment ?? null, old_card: seed.targets[0], line: original.id });
            assert.equal(state.archived, 1);
            assert.equal(state.remaining_miss, 0);
            if (unmissed) assert.equal(state.old, null);
            else assert.equal(JSON.parse(state.old[0]).v1.rating, "Again");
            assert.equal(state.corrected_learning, 0);
            assert.equal(state.retries.length, 1);
            const [[replacement, answers, obligation, offset]] = state.retries;
            assert.notEqual(replacement, seed.targets[0]);
            assert.deepEqual(JSON.parse(answers), ["d2d3"]);
            assert.equal(obligation, null, "The corrected version has no unearned assessment");
            if (unmissed) assert.equal(offset, 0);
            else assert.ok(offset >= 5 && offset <= 20, "The corrected position receives normal repeat spacing");
            assert.deepEqual(await api("openings/edit", command), receipt);
            assert.equal(sqlite(database, `print(json.dumps(con.execute(
 "SELECT available_after-s.selected FROM queue_pending CROSS JOIN queue_state s WHERE card_id=?",
 (v['replacement'],)).fetchone()[0]))`, { replacement }), offset);
            verifySave.resolve();
          } catch (error) {
            verifySave.reject(error);
          } finally {
            await intercepted.fulfill({ response });
          }
        });
        await button(page, "Save and return to Study").click();
        await saveVerified;
        if (delayReceipt) {
          try {
            await receivedStatus.promise;
            await button(page, "Study").click();
            await button(page, "Next card").click();
            await page.getByRole("heading", { name: "Play d3", exact: true }).waitFor();
            await button(page, "Edit repertoire move").click();
            const notation = page.getByLabel("Line moves");
            const newDraft = "1. e4 e5 2. Nf3 Nc6 3. Bc4 Bc5 4. O-O";
            await notation.fill(newDraft);
            assert.ok(await button(page, "Save and return to Study").isEnabled());

            const key = "tempo-line-edit:" + original.dataset;
            assert.ok(await page.evaluate(key => localStorage.getItem(key), key),
              "The committed edit remains journaled while its response is held");
            const commandsBeforeReceipt = commands.length;
            releaseResponse();
            await page.evaluate(() => new Promise(resolve => requestAnimationFrame(() => requestAnimationFrame(resolve))));
            assert.equal(await notation.count(), 1, "The old receipt must leave the new editor open");
            assert.equal(await notation.inputValue(), newDraft, "The old receipt must preserve the new draft");
            assert.equal(commands.length, commandsBeforeReceipt, "The old receipt cannot advance the newer exercise");
            await button(page, "Cancel").click();
            await button(page, "Openings").click();
            await page.getByText("Context qualification saved.", { exact: true }).waitFor();
            await page.waitForFunction(key => localStorage.getItem(key) === null, key);
            assert.deepEqual(faults, []);
            return;
          } finally {
            releaseResponse();
          }
        }
        const savedNotice = page.getByText(unmissed ? "Repertoire move saved."
          : "Repertoire move saved. Study reset the missed position and added it back to your queue.", { exact: true });
        await savedNotice.waitFor();
        await page.getByRole("heading", { name: "Study", exact: true }).waitFor();
        const teach = page.getByRole("heading", { name: "Play d3", exact: true });
        await teach.waitFor();
        assert.equal(await button(page, "Next card").count(), 0);
        await sameBoard(page, position(route, 6));
        const accepted = openingResponse(page, "play");
        await move(page, "d2d3", false);
        const completed = (await (await accepted).json()).view;
        assert.equal(completed.opening.phase, "complete");
        assert.equal(completed.opening.feedback.rating, "Good");
        assert.deepEqual(completed.opening.feedback.moves, ["d2d3"]);
        await page.getByText("Practiced d3", { exact: true }).waitFor();
        assert.equal(await savedNotice.count(), 0);
        assert.deepEqual(forbidden.filter(path => path !== "/api/openings/edit/status"),
          ["/api/openings/edit", "/api/openings/edit", "/api/openings/edit"]);
        assert.ok(forbidden.includes("/api/openings/edit/status"));
        assert.deepEqual(wrongViews, []);
        assert.deepEqual(faults, []);
        return;
      }
      if (name === "retained-arrival") {
        // Sample the first rendered board on navigation, even if resume then
        // changes it before the learner can make a move.
        await page.addInitScript(() => {
          function sample() {
            const board = document.querySelector("cg-board");
            const pawn = [...board?.querySelectorAll("piece.white.pawn") ?? []]
              .find(piece => ["e2", "e4"].includes(piece.cgKey));
            if (pawn) window.firstOpeningPawn = pawn.cgKey;
            else requestAnimationFrame(sample);
          }
          requestAnimationFrame(sample);
        });
        const next = page.waitForResponse(response => response.url().endsWith("/api/study/next") && response.ok());
        await page.goto(origin);
        const issued = await (await next).json();
        const start = new Chess();
        const prompt = position(route, 1);
        assert.deepEqual(issued.opening.arrival, { fen: start.fen(), moves: ["e2e4"] });
        await page.waitForFunction(() => window.firstOpeningPawn !== undefined);
        assert.equal(await page.evaluate(() => window.firstOpeningPawn), "e2", "Fresh issuance shows the opponent move");
        await ready(page, "Your move");
        await sameBoard(page, prompt);

        const effects = snapshot(database);
        const current = page.waitForResponse(response => response.url().endsWith("/api/study") && response.ok());
        await page.reload();
        const restored = await (await current).json();
        await page.waitForFunction(() => window.firstOpeningPawn !== undefined);
        assert.equal(await page.evaluate(() => window.firstOpeningPawn), "e4", "Restored Current mounts its settled position");
        assert.equal(restored.opening.arrival, undefined);
        assert.equal(restored.opening.run, issued.opening.run);
        assert.equal(restored.fen, issued.fen);
        await ready(page, "Your move");
        assert.deepEqual(await api("study/next", { after: null, dataset: restored.dataset }), restored,
          "Next also delivers settled Current if another request already issued the run");
        assert.deepEqual(snapshot(database), effects);
        assert.deepEqual(commands, []);
        assert.deepEqual(forbidden, []);
        assert.deepEqual(faults, []);
        return;
      }
      if (name === "recovery-isolation") {
        const issued = await api("study/next", { after: null });
        const foreign = "another-dataset";
        const pending = [
          { version: 1, dataset: foreign, attempt: 990000, action: { kind: "reveal" } },
          { version: 1, dataset: issued.dataset, attempt: 990001, action: { kind: "reveal" } },
        ];
        const journal = intents => page.evaluate(intents => new Promise((resolve, reject) => {
          const request = indexedDB.open("tempo-study-answer-journal", 1);
          request.onupgradeneeded = () => {
            request.result.createObjectStore("pending");
            request.result.createObjectStore("metadata");
          };
          request.onerror = () => reject(request.error);
          request.onsuccess = () => {
            const db = request.result;
            const tx = db.transaction("pending", intents ? "readwrite" : "readonly");
            const store = tx.objectStore("pending");
            const read = intents ? null : store.getAll();
            for (const intent of intents ?? []) store.put(intent, [intent.dataset, intent.attempt, "reveal"]);
            tx.oncomplete = () => { db.close(); resolve(read?.result); };
            tx.onabort = () => reject(tx.error);
          };
        }), intents);
        await page.route("**/journal-fixture", intercepted => intercepted.fulfill({ body: "<html>Fixture</html>", contentType: "text/html" }));
        await page.goto(origin + "/journal-fixture");
        await journal(pending);
        const delivered = [];
        let releaseFailure, observedDelivery;
        const held = new Promise(resolve => { releaseFailure = resolve; });
        const starting = new Promise(resolve => { observedDelivery = resolve; });
        await page.route("**/api/study/answer", async intercepted => {
          delivered.push(intercepted.request().postDataJSON());
          observedDelivery();
          if (delivered.length === 1) {
            await held;
            return intercepted.fulfill({ status: 503, json: { error: "Test delivery unavailable" } });
          }
          return intercepted.continue();
        });
        try {
          await page.goto(origin);
          const startDeadline = AbortSignal.timeout(5000);
          await Promise.race([starting, new Promise((_, reject) => {
            startDeadline.addEventListener("abort", () => reject(new Error("Scoped background recovery did not start")));
          })]);
          await ready(page, "Your move");
          await playPrefix(page, route[0], mobile);
          await ready(page, "Your move");
          await sameBoard(page, position(route, 2));
          assert.deepEqual(delivered, [{ dataset: issued.dataset, attempt: 990001, played: null }]);
          assert.equal(snapshot(database).grades, initial.grades);
          assert.equal(snapshot(database).coverage, initial.coverage + 1);
        } finally {
          releaseFailure();
        }
        await button(page, "Retry saved command").waitFor();
        assert.deepEqual((await journal()).sort((a, b) => a.attempt - b.attempt), pending);
        await sameBoard(page, position(route, 2));
        const terminal = page.waitForResponse(response => response.url().endsWith("/api/study/answer") && response.status() === 409);
        await button(page, "Retry saved command").click();
        await terminal;
        await button(page, "Retry saved command").waitFor({ state: "hidden" });
        assert.deepEqual(await journal(), [pending[0]]);
        assert.deepEqual(delivered, Array(2).fill({ dataset: issued.dataset, attempt: 990001, played: null }));
        assert.equal(snapshot(database).grades, initial.grades);
        assert.deepEqual(forbidden, []);
        assert.deepEqual(faults, []);
        return;
      }
      await page.goto(origin);
      await page.getByRole("heading", { name: "Context qualification", exact: true }).waitFor();
      if (name === "drill-without-games") {
        const rep = await api("openings/repertoires").then(rows => rows[0].id);
        await api("openings", {
          name: "Second opponent reply", color: "white", source_opening: rep,
          route: { fen: "", moves: ["e2e4", "c7c5", "g1f3"] },
        });
        sqlite(database, `con.execute("INSERT OR IGNORE INTO learning SELECT id,1,1,1,2 FROM active_cards WHERE kind='opening'")
con.execute("DROP TABLE drill_game_misses")
print('null')`);
        const before = snapshot(database);
        const press = locator => mobile ? locator.tap() : locator.click();
        await press(button(page, "Drill"));
        await press(page.getByRole("button", { name: /Context qualification.*white/ }));
        await page.getByText("Your move.", { exact: true }).waitFor();
        const accepted = page.waitForResponse(response => response.url().endsWith("/api/drill/move"));
        await move(page, "e2e4", mobile);
        const response = await accepted;
        assert.equal(response.status(), 200, await response.text());
        const view = await response.json();
        assert.equal(view.status, "playing");
        assert.deepEqual(view.playback.moves, ["e2e4", view.last_move]);
        assert.ok(["e7e5", "c7c5"].includes(view.last_move));
        await sameBoard(page, position(view.playback.moves));
        await button(page, "Show move").and(page.locator(":enabled")).waitFor();
        assert.deepEqual(snapshot(database), before);
        assert.deepEqual(faults, []);
        return;
      }
      if (name === "drill") {
        await api("settings/opening-playback", { delay_ms: 500 });
        const pauseReads = [];
        page.on("response", response => {
          if (response.url().endsWith("/api/settings/opening-playback") && response.ok()) pauseReads.push(response);
        });
        const press = locator => mobile ? locator.tap() : locator.click();
        const select = name => press(page.getByRole("button", { name }));
        const drillCalls = [];
        const nav = page.getByRole("navigation", { name: "Main navigation" });
        if (mobile) {
          assert.deepEqual(await nav.getByRole("button").allTextContents(), ["Study", "Drill", "Tactics", "Settings"]);
          const unauthorized = await page.request.post(origin + "/api/drill/start", { data: {} });
          assert.equal(unauthorized.status(), 403);
        }
        const recordDrillCall = request => {
          const endpoint = new URL(request.url()).pathname;
          if (endpoint.startsWith("/api/")) drillCalls.push(request.method() + " " + endpoint);
        };
        const pauseRead = page.waitForResponse(response => response.url().endsWith("/api/settings/opening-playback"));
        page.on("request", recordDrillCall);
        await press(button(nav, "Drill"));
        assert.equal((await (await pauseRead).json()).delay_ms, 500);
        assert.equal(await button(nav, "Drill").getAttribute("aria-current"), "page");
        await select(/Context qualification.*white/);
        await page.getByText("Your move.", { exact: true }).waitFor();
        if (mobile) {
          const tabRows = await nav.getByRole("button").evaluateAll(tabs =>
            tabs.map(tab => tab.getBoundingClientRect().top));
          assert.equal(new Set(tabRows).size, 1, "Private tabs fit on one row at 320 px");
          const board = await page.locator("cg-board").boundingBox();
          assert.ok(board.x >= 0 && board.x + board.width <= 320);
          assert.ok(await page.evaluate(() => document.documentElement.scrollWidth <= innerWidth));
        }
        const before = snapshot(database);
        await move(page, "d2d4", mobile);
        await page.getByText("Try again.", { exact: true }).waitFor();
        await sameBoard(page, new Chess());
        await press(button(page, "Show move"));
        await page.getByText("Play e4", { exact: true }).waitFor();
        const previews = [["e2", "e4"], ["e7", "e5"]];
        await trackDrillMotion(page, previews);
        const accepted = Promise.withResolvers();
        const releaseMove = Promise.withResolvers();
        await page.route("**/api/drill/move", async intercepted => {
          const response = await intercepted.fetch();
          assert.equal(response.status(), 200);
          accepted.resolve({ command: intercepted.request().postDataJSON(), view: await response.json() });
          await releaseMove.promise;
          await intercepted.abort();
        }, { times: 1 });
        await move(page, route[0], mobile);
        const lost = await accepted.promise;
        // A network response is still withheld after the server has accepted
        // the move. The real board must keep the learner's committed drop.
        try {
          await sameBoard(page, position(route, 1));
          await page.waitForFunction(() => !document.querySelector("cg-board piece.anim"));
          assert.equal(await button(page, "Show move").isDisabled(), true);
        } finally {
          releaseMove.resolve();
        }
        await button(page, "Retry").waitFor();
        await sameBoard(page, position(route, 1));
        const replayed = page.waitForResponse(response => response.url().endsWith("/api/drill/move"));
        await press(button(page, "Retry"));
        const recovered = await replayed;
        assert.deepEqual(recovered.request().postDataJSON(), lost.command);
        assert.deepEqual(await recovered.json(), lost.view);
        await page.locator("cg-board piece.black.pawn.anim").waitFor({ state: "attached" });
        await page.evaluate(() => {
          const key = "tempo-v2-piece-glide-ms";
          localStorage.setItem(key, "80");
          window.dispatchEvent(new StorageEvent("storage", { key, newValue: "80", storageArea: localStorage }));
        });
        await button(page, "Show move").and(page.locator(":enabled")).waitFor();
        const trace = await page.evaluate(() => {
          const { frames, board } = window.drillMotion;
          delete window.drillMotion;
          return { frames, replaced: board !== document.querySelector("cg-board") };
        });
        assert.equal(trace.replaced, false);
        assertMonotonePly(trace.frames.map(frame => frame.ranks[0]), 6, 4);
        assertMonotonePly(trace.frames.map(frame => frame.ranks[1]), 1, 3);
        const reply = trace.frames.find(frame => frame.ranks[1] > 1.02);
        const learnerSettled = trace.frames.find(frame => frame.ranks[0] <= 4.005 && !frame.animating);
        assert.ok(reply.at - learnerSettled.at >= 450, "Drill must use the saved opening pause");
        assert.equal(pauseReads.length, 1);
        assert.equal((await pauseReads[0].json()).delay_ms, 500);
        assert.ok(trace.frames.filter(frame => frame.animating).every(frame => frame.locked));
        assert.deepEqual(lost.view.playback.moves, route.slice(0, 2));
        assert.equal(lost.view.playback.before, new Chess().fen());
        const restarted = page.waitForRequest(r => r.url().endsWith("/api/drill/restart"));
        for (const ply of [2, 4, 6]) {
          await sameBoard(page, position(route, ply));
          await button(page, "Show move").and(page.locator(":enabled")).waitFor();
          await move(page, route[ply], mobile);
        }
        await page.getByText("Line complete", { exact: true }).waitFor();
        const completed = Date.now();
        assert.equal(await page.locator("cg-board piece.anim").count(), 0);
        await restarted;
        assert.ok(Date.now() - completed >= 850, "The restart pause must begin after the final move settles");
        await sameBoard(page, new Chess());
        assert.deepEqual(snapshot(database), before);
        // A queued but unintroduced root cuts off even introduced descendants.
        sqlite(database, "con.execute('DELETE FROM learning WHERE card_id=?',(v[0],))\nprint('null')", [seed.prefix[0]]);
        await press(button(page, "Restart line"));
        await page.getByText("Introduce an opening move in Study to start drilling this repertoire.").waitFor();
        const black = await api("openings", { name: "Black drill", color: "black", route: { fen: "", moves: ["e2e4","c7c5"] } });
        await api("openings", { name: "Queen pawn", color: "black", source_opening: black.id, route: { fen: "", moves: ["d2d4","d7d5"] } });
        sqlite(database, "con.execute(\"INSERT INTO learning SELECT id,1,1,1,2 FROM cards WHERE color='black' AND kind='opening'\")\nprint('null')");
        await press(button(page, "Stop"));
        await trackDrillMotion(page, [["d2", "d4"], ["e2", "e4"]]);
        const blackStart = page.waitForResponse(r => r.url().endsWith("/api/drill/start"));
        await select(/\(black\)/);
        const blackView = await (await blackStart).json();
        assert.equal(blackView.color, "black");
        assert.ok(["d2d4","e2e4"].includes(blackView.last_move));
        assert.deepEqual(blackView.playback, { before: new Chess().fen(), moves: [blackView.last_move], reset: true });
        await sameBoard(page, position([blackView.last_move]));
        await button(page, "Show move").and(page.locator(":enabled")).waitFor();
        await page.evaluate(() => new Promise(resolve => requestAnimationFrame(resolve)));
        const arrival = await page.evaluate(() => {
          const { frames } = window.drillMotion;
          delete window.drillMotion;
          return frames;
        });
        assertMonotonePly(arrival.map(frame => frame.ranks[Number(blackView.last_move === "e2e4")]), 1, 3);
        assert.ok(arrival.filter(frame => frame.animating).every(frame => frame.locked));
        await move(page, blackView.last_move === "d2d4" ? "d7d5" : "c7c5", mobile, true);
        await page.getByText("Line complete", { exact: true }).waitFor();
        const promotionFen = "1r5k/P7/8/8/8/8/8/7K w - - 0 1";
        const promotion = await api("openings", {
          name: "Promotion drill", color: "white", route: { fen: promotionFen, moves: ["a7b8n"] },
        });
        sqlite(database, `con.execute("INSERT INTO learning SELECT id,1,1,1,2 FROM active_cards WHERE repertoire_id=?",(v,))
print('null')`, promotion.id);
        await press(button(page, "Stop"));
        await select(/Promotion drill.*white/);
        await button(page, "Show move").and(page.locator(":enabled")).waitFor();
        const promotionReceived = Promise.withResolvers();
        const releasePromotion = Promise.withResolvers();
        await page.route("**/api/drill/move", async intercepted => {
          const response = await intercepted.fetch();
          promotionReceived.resolve(await response.json());
          await releasePromotion.promise;
          await intercepted.fulfill({ response });
        }, { times: 1 });
        try {
          await move(page, "a7b8", mobile);
          await press(button(page, "Knight"));
          assert.equal((await promotionReceived.promise).status, "complete");
          const promoted = new Chess(promotionFen);
          promoted.move({ from: "a7", to: "b8", promotion: "n" });
          await sameBoard(page, promoted);
          await page.waitForFunction(() => !document.querySelector("cg-board piece.anim, cg-board piece.fading"));
          assert.equal(await page.locator("cg-board piece.pawn, cg-board piece.black.rook").count(), 0,
            "The promoted piece replaces the dropped pawn and captured rook while delivery is pending");
        } finally {
          releasePromotion.resolve();
        }
        await page.getByText("Line complete", { exact: true }).waitFor();
        await press(button(page, "Stop"));
        // Leave while the server has started a session but its view is in transit.
        let releaseStart, receivedStart;
        const release = new Promise(resolve => { releaseStart = resolve; });
        const received = new Promise(resolve => { receivedStart = resolve; });
        await page.route("**/api/drill/start", async intercepted => {
          const response = await intercepted.fetch();
          receivedStart(await response.json());
          await release;
          await intercepted.fulfill({ response });
        }, { times: 1 });
        await select(/Context qualification.*white/);
        const delayed = await received;
        const closed = page.waitForResponse(response => response.url().endsWith("/api/drill/stop")
          && response.request().postDataJSON().session_id === delayed.session_id);
        page.off("request", recordDrillCall);
        assert.deepEqual(drillCalls.filter(call => !/^(GET \/api\/(openings\/repertoires|settings\/opening-playback)|POST \/api\/drill\/(start|move|reveal|restart|continue|stop))$/.test(call)), []);
        await press(button(nav, "Study"));
        releaseStart();
        const closeResponse = await closed;
        assert.equal(closeResponse.status(), 200);
        assert.deepEqual(closeResponse.request().postDataJSON(), {
          session_id: delayed.session_id, incarnation: delayed.incarnation, revision: delayed.revision,
        });
        assert.deepEqual(faults, []);
        return;
      }
      await cleanControls(page);
      if (name === "unknown-prefix") {
        await ready(page, "Your move");
        assert.deepEqual(commands.map(command => command.action.kind), ["replay", "advance"]);
        assert.equal(snapshot(database).coverage, 0, "Showing unknown context never marks recall coverage");
        await sameBoard(page, position(route, 2));
      } else if (name === "recall-miss") {
        await ready(page, "Your move");
        // A delayed optional read must not hold the correction command or paint
        // the following blind prompt, even when its old answer is usable.
        let oldRead;
        const pendingCue = new Promise(resolve => { oldRead = resolve; });
        await page.route("**/api/study/game-departure?**", route => {
          if (route.request().url().includes("revision=1")) oldRead(route);
          else return route.fulfill({ status: 503, json: { error: "Unavailable" } });
        });
        const missed = openingResponse(page, "reveal");
        await button(page, "Reveal answer").click();
        const view = (await (await missed).json()).view;
        assert.equal(view.opening.phase, "correction");
        assert.equal(view.opening.feedback.rating, "Again");
        assert.equal(view.opening.guide, "e2e4");
        await page.getByText("Your repertoire move is e4.", { exact: true }).waitFor();
        await page.getByText("Marked for review", { exact: true }).waitFor();
        await page.locator('svg.cg-shapes line[stroke="#4f8a59"]').waitFor({ state: "attached" });
        await sameBoard(page, new Chess());
        const stale = await pendingCue;
        const beforeCorrection = snapshot(database);
        assert.equal(beforeCorrection.grades, initial.grades + 1);
        const advanced = openingResponse(page, "advance");
        await button(page, "Play shown move").click();
        await advanced;
        await ready(page, "Your move");
        await stale.fulfill({ json: { day: "2026-11-24", movement: "d2d4" } });
        assert.equal(await page.getByText(/you played d4 here/i).count(), 0);
        assert.equal(snapshot(database).grades, beforeCorrection.grades, "Guided correction cannot grade again");
        assert.equal(await page.getByText(/Opening review complete/).count(), 0);
      } else if (name === "recovery") {
        await ready(page, "Your move");
        let lost, intent;
        await page.route(exercisePath, async intercepted => {
          intent = intercepted.request().postDataJSON();
          const response = await intercepted.fetch();
          assert.equal(response.status(), 200);
          lost = await response.json();
          await intercepted.abort();
        }, { times: 1 });
        await move(page, "e2e4", mobile);
        await button(page, "Retry").waitFor();
        const afterLost = snapshot(database);
        const replayed = openingResponse(page, "play");
        const advanced = openingResponse(page, "advance");
        await page.reload();
        const replay = await replayed;
        assert.deepEqual(replay.request().postDataJSON(), intent);
        assert.deepEqual(await replay.json(), lost);
        await advanced;
        const recovered = snapshot(database);
        assert.equal(recovered.grades, afterLost.grades);
        assert.equal(recovered.coverage, afterLost.coverage);
        assert.equal(recovered.receipts, afterLost.receipts + 1, "Only Advance adds a receipt after exact replay");
      } else {
        await sameBoard(page, new Chess());
        await playPrefix(page, route[0], mobile);
      }
      for (const ply of [2, 4]) await playPrefix(page, route[ply], mobile);
      await ready(page, "Your move");
      await sameBoard(page, position(route, 6));
      if (name === "recall-miss") {
        await button(page, "Reveal answer").click();
        await page.getByText("Your repertoire move is c3.", { exact: true }).waitFor();
        const beforeTargetCorrection = snapshot(database).grades;
        const leave = openingResponse(page, "leave", reply => reply.view === null);
        await button(page, "Play shown move").click();
        await leave;
        await page.getByRole("status").filter({ hasText: "Opening review complete. c3 is marked for review." }).waitFor();
        assert.equal(snapshot(database).grades, beforeTargetCorrection);
        assert.equal(sqlite(database, "print(con.execute('SELECT settled FROM opening_session_run ORDER BY id LIMIT 1').fetchone()[0])"), 1);
      } else {
        const completed = await finishTarget(page, route[6], mobile);
        assert.equal(positionKey(completed.fen), positionKey(position(route, 7).fen()));
      }
      if (name === "italian") {
        await ready(page, "Your move");
        await page.getByRole("heading", { name: "Context qualification", exact: true }).waitFor();
        await sameBoard(page, position(knights, 6));
        const second = await finishTarget(page, knights[6], mobile);
        assert.equal(positionKey(second.fen), positionKey(position(knights, 7).fen()));
        assert.deepEqual(commands.filter(command => command.action.kind === "play").map(command => command.action.movement),
          ["e2e4", "g1f3", "f1c4", "c2c3", "d2d3"]);
        assert.equal(commands.filter(command => command.action.kind === "replay").length, 3,
          "Two Knights replays the three shared learner moves already recalled in Giuoco Piano");
      }
      const final = snapshot(database);
      assert.equal(final.grades, initial.grades + (name === "italian" ? 2 : name === "recall-miss" ? 2 : 1));
      if (name !== "recall-miss") {
        const rows = state => state.learning.filter(row => seed.prefix.includes(row[0]));
        assert.deepEqual(rows(final), rows(initial), "Successful contextual recall cannot update Learning");
      }
      await cleanControls(page);
      assert.deepEqual(forbidden, [], "Study must perform zero optional/source/authoring reads");
      assert.deepEqual(wrongViews, [], "Every selection source must issue the contextual opening controller");
      assert.deepEqual(faults, []);
    } catch (error) {
      throw new Error(`${error.message}\nVisible UI: ${await page.locator("body").innerText()}\nCommands: ${JSON.stringify(commands)}\nState: ${JSON.stringify(snapshot(database))}`, { cause: error });
    } finally {
      await context.close();
    }
  });
}

(async () => {
  const browser = await chromium.launch({ executablePath: process.env.TEMPO_QUALIFY_CHROME });
  let passed = 0;
  try {
    if (predecessor) {
      for (const accepted of [true, false]) {
        await qualifyPredecessorEdit(browser, accepted);
        console.log(`PASS desktop: predecessor edit ${accepted ? "accepted with lost delivery" : "not delivered"}`);
      }
      return;
    }
    const mobileModes = process.env.TEMPO_QUALIFY_DESKTOP_ONLY === "1" ? [false] : [false, true];
    for (const mobile of mobileModes) for (const name of cases.filter(name => !selectedCase || name === selectedCase)) {
      if (mobile && process.env.TEMPO_QUALIFY_LOCAL_ONLY === "1" && !["repertoire-library", "edit-move-review"].includes(name)) continue;
      if (mobile && ["edit-line", "edit-line-shared", ...studyEditCases].includes(name)) continue;
      await journey(browser, name, mobile);
      passed++;
      console.log(`PASS ${mobile ? (["repertoire-library", "edit-move-review"].includes(name) ? "local-mobile" : "private-mobile") : "desktop"}: ${name}`);
    }
  } finally {
    await browser.close();
  }
  console.log(`${passed} real-server contextual opening journeys passed.`);
})().catch(error => { console.error(error); process.exitCode = 1; });
