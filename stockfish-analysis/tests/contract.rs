use serde_json::{Value, json};
use shakmaty::{CastlingMode, Chess, Position, fen::Fen, uci::UciMove};
use std::{
    collections::HashSet,
    env, fs,
    io::Write,
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::atomic::{AtomicUsize, Ordering},
    time::{Duration, Instant},
};
use tempo_stockfish_analysis::{Analysis, AnalysisCache, CacheFuture, CachedAnalysis, Coverage, Error, Options, Request, Stockfish};
use tokio::time::{sleep, timeout};

const THREE_ROOTS: &str = "rnbq1r2/1ppp2kp/3n4/3B4/pP6/N1PpB3/P6P/R3K1R1 b Q - 0 1";
const START: &str = "rnbqkbnr/pppppppp/8/8/8/8/PPPPPPPP/RNBQKBNR w KQkq - 0 1";

fn cli(engine: &Path, request: Value) -> (bool, Value) {
    let mut child = Command::new(env!("CARGO_BIN_EXE_tempo-stockfish-analysis"))
        .arg(engine)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    write!(child.stdin.take().unwrap(), "{request}").unwrap();
    let response = child.wait_with_output().unwrap();
    let json = serde_json::from_slice(&response.stdout).unwrap();
    (response.status.success(), json)
}

fn evaluated(engine: &Path, fen: &str, options: Value) -> Value {
    let (success, reply) = cli(engine, json!({ "fen": fen, "options": options }));
    assert!(success, "{reply}");
    assert_eq!(reply["status"], "evaluated");
    reply
}

fn roots(reply: &Value) -> HashSet<&str> {
    let lines = reply["lines"].as_array().unwrap();
    let distinct: HashSet<_> = lines
        .iter()
        .map(|line| line["first_move"].as_str().unwrap())
        .collect();
    assert_eq!(distinct.len(), lines.len());
    distinct
}

#[test]
#[ignore = "needs a host-provisioned Stockfish 19 binary"]
fn native_cli_covers_legal_moves_and_white_relative_scores() {
    let engine =
        PathBuf::from(env::var_os("TEMPO_TEST_STOCKFISH").expect("set TEMPO_TEST_STOCKFISH"));
    let (success, full) = cli(&engine, json!({ "fen": START }));
    assert!(success, "{full}");
    assert_eq!(full["depth"], 10);
    assert_eq!(full["engine"], "Stockfish 19");
    assert_eq!(roots(&full).len(), 20);

    let complex = "r3k2r/p1ppqpb1/bn2pnp1/3PN3/1p2P3/2N2Q1p/PPPBBPPP/R3K2R w KQkq - 0 1";
    let board: Chess = complex
        .parse::<Fen>()
        .unwrap()
        .into_position(CastlingMode::Standard)
        .unwrap();
    let legal: HashSet<_> = board
        .legal_moves()
        .into_iter()
        .map(|play| UciMove::from_move(play, CastlingMode::Standard).to_string())
        .collect();
    assert_eq!(legal.len(), 48);
    let reply = evaluated(&engine, complex, json!({ "depth": 8 }));
    assert_eq!(roots(&reply), legal.iter().map(String::as_str).collect());

    let selected = evaluated(
        &engine,
        START,
        json!({ "coverage": { "kind": "moves", "moves": ["e2e4", "f2f3"] } }),
    );
    assert_eq!(roots(&selected), HashSet::from(["e2e4", "f2f3"]));
    assert_eq!(selected["lines"][0]["first_move"], "e2e4");

    let black = "6k1/5ppp/8/8/8/8/5PPP/3Q2K1 b - - 0 1";
    let reply = evaluated(
        &engine,
        black,
        json!({ "coverage": { "kind": "top", "count": 2 } }),
    );
    let scores: Vec<_> = reply["lines"]
        .as_array()
        .unwrap()
        .iter()
        .map(|line| line["score"]["white"].as_i64().unwrap())
        .collect();
    assert_eq!(scores.len(), 2);
    assert!(scores[0] > 0 && scores[0] <= scores[1], "{scores:?}");

    let black_mates = "8/8/8/8/8/5kq1/8/7K b - - 0 1";
    let mate = evaluated(
        &engine,
        black_mates,
        json!({ "coverage": { "kind": "top", "count": 1 } }),
    );
    assert_eq!(
        mate["lines"][0]["score"],
        json!({ "kind": "mate", "winner": "black", "moves": 1 })
    );

    let promotion = "7k/P7/8/8/8/8/8/7K w - - 0 1";
    let reply = evaluated(&engine, promotion, json!({ "depth": 5 }));
    let moves = roots(&reply);
    for suffix in ['q', 'r', 'b', 'n'] {
        assert!(moves.contains(format!("a7a8{suffix}").as_str()), "{reply}");
    }
}

#[test]
fn terminal_and_bad_input_resolve_before_launch() {
    let missing = Path::new("/nonexistent/stockfish");
    let (ok, reply) = cli(missing, json!({ "fen": "7k/6Q1/5K2/8/8/8/8/8 b - - 0 1" }));
    assert!(ok);
    assert_eq!(
        reply,
        json!({ "status": "terminal", "outcome": { "kind": "checkmate", "winner": "white" } })
    );
    let (ok, reply) = cli(missing, json!({ "fen": "7k/5K2/6Q1/8/8/8/8/8 b - - 0 1" }));
    assert!(ok);
    assert_eq!(reply["outcome"]["kind"], "stalemate");

    for input in [
        json!({ "fen": "" }),
        json!({ "fen": format!("{START}\nquit") }),
        json!({ "fen": START.replace("KQkq", "HAha") }),
        json!({ "fen": START.replace("KQkq", "KKKK") }),
        json!({ "fen": START.replace("/8/", "/44/") }),
        json!({ "fen": START.replace("0 1", "0 0") }),
        json!({ "fen": "8/8/8/8/8/2k5/8/K7[Pn] w - - 0 1" }),
        json!({ "fen": "8/8/8/8/8/2k5/8/K7 w - - 1+2 0" }),
        json!({ "fen": START.replace("0 1", "32768 1") }),
        json!({ "fen": START.replace("0 1", "0 100001") }),
        json!({ "fen": START, "options": { "coverage": { "kind": "all", "moves": ["e2e4"] } } }),
        json!({ "fen": START, "options": { "depth": 19 } }),
        json!({ "fen": START, "options": { "coverage": { "kind": "moves", "moves": ["e2e4", "e2e4"] } } }),
        json!({ "fen": START, "options": { "coverage": { "kind": "moves", "moves": ["e2e5"] } } }),
    ] {
        let (ok, reply) = cli(missing, input);
        assert!(!ok);
        assert_eq!(reply["error"]["kind"], "invalid_request");
    }
    let (ok, reply) = cli(missing, json!({ "fen": START }));
    assert!(!ok);
    assert_eq!(reply["error"]["kind"], "engine_unavailable");
}

#[tokio::test]
async fn contention_and_cancellation_keep_one_physical_slot() {
    let fixture = Fixture::new("exec /bin/sleep 30");
    let stockfish = fixture.stockfish();
    let (stop, cancelled) = tokio::sync::oneshot::channel();
    let service = stockfish.clone();
    let work = tokio::spawn(async move {
        service
            .analyze_until(start(), async {
                let _ = cancelled.await;
            })
            .await
    });
    let pid = fixture.pid().await;
    assert_eq!(stockfish.analyze(start()).await, Err(Error::Busy));
    stop.send(()).unwrap();
    assert_eq!(work.await.unwrap(), Err(Error::Cancelled));
    assert_dead(&pid);

    fs::remove_file(fixture.path.join("pid")).unwrap();
    let service = stockfish.clone();
    let work = tokio::spawn(async move { service.analyze(start()).await });
    let pid = fixture.pid().await;
    work.abort();
    timeout_reap(&pid).await;
    assert_dead(&pid);
}

#[derive(Default)]
struct StalledCache {
    lookups: AtomicUsize,
    writes: AtomicUsize,
}

impl AnalysisCache for StalledCache {
    fn get(&self, _: String, _: Instant) -> CacheFuture<'_, Option<CachedAnalysis>> {
        self.lookups.fetch_add(1, Ordering::Relaxed);
        Box::pin(std::future::pending())
    }

    fn put(&self, _: String, _: Analysis, _: Instant) -> CacheFuture<'_, ()> {
        self.writes.fetch_add(1, Ordering::Relaxed);
        Box::pin(std::future::pending())
    }
}

fn three_root_fixture(before_handshake: &str) -> Fixture {
    Fixture::new(&format!(
        r#"{before_handshake}
printf 'id name Stockfish fixture\nuciok\n'
while IFS= read -r line; do
    case "$line" in
        isready) printf 'readyok\n' ;;
        'go depth 10')
            printf 'info depth 10 multipv 1 score cp 20 pv d8g5\ninfo depth 10 multipv 2 score cp 15 pv g7f6\ninfo depth 10 multipv 3 score cp 9 pv g7h8\nbestmove d8g5\n'
            ;;
        go*) exit 1 ;;
    esac
done"#
    ))
}

#[tokio::test]
async fn stalled_cache_reads_and_writes_do_not_trap_engine_results() {
    let fixture = three_root_fixture("");
    let cache = std::sync::Arc::new(StalledCache::default());
    let engine = fixture.stockfish().with_cache(cache.clone());
    let result = timeout(Duration::from_secs(2), engine.analyze(Request {
        fen: THREE_ROOTS.into(),
        options: Options::default(),
    })).await.expect("stalled cache trapped the engine result").unwrap();
    let Analysis::Evaluated { depth: 10, lines, .. } = result else {
        panic!("expected a complete fresh search");
    };
    assert_eq!(lines.len(), 3);
    assert_eq!(cache.lookups.load(Ordering::Relaxed), 1);
    assert_eq!(cache.writes.load(Ordering::Relaxed), 1);
    assert_dead(&fixture.pid().await);
}

#[tokio::test]
async fn separate_lane_does_not_wait_for_an_unfinished_exact_search() {
    let fixture = three_root_fixture(r#"
if mkdir "${0%/*}/first" 2>/dev/null; then
    cp "${0%/*}/pid" "${0%/*}/first/pid"
    exec /bin/sleep 30
fi"#);
    let cache = std::sync::Arc::new(StalledCache::default());
    let background = fixture.stockfish().with_cache(cache.clone());
    let interactive = background.separate_lane();
    let (cancel, cancelled) = tokio::sync::oneshot::channel();
    let work = tokio::spawn(async move {
        background.analyze_until(
            Request { fen: THREE_ROOTS.into(), options: Options::default() },
            async { let _ = cancelled.await; },
        ).await
    });
    let old_pid = timeout(Duration::from_secs(2), async {
        loop {
            if let Ok(pid) = fs::read_to_string(fixture.path.join("first/pid"))
                && let Ok(pid) = pid.trim().parse::<u32>()
            {
                break pid.to_string();
            }
            sleep(Duration::from_millis(10)).await;
        }
    }).await.unwrap();
    let request = || Request {
        fen: THREE_ROOTS.into(),
        options: Options { depth: 10, coverage: Coverage::Top { count: 5 } },
    };
    let interactive_result = timeout(Duration::from_secs(2), interactive.analyze(request())).await;
    assert!(is_alive(&old_pid));
    cancel.send(()).unwrap();
    assert_eq!(work.await.unwrap(), Err(Error::Cancelled));
    assert_dead(&old_pid);
    let result = interactive_result.expect("another lane's search held the cache flight").unwrap();
    assert!(matches!(result, Analysis::Evaluated { depth: 10, .. }));
    assert_eq!(cache.lookups.load(Ordering::Relaxed), 2);
    // A later lane can still reuse the completed frame without a disk lookup.
    assert_eq!(interactive.separate_lane().analyze(request()).await.unwrap(), result);
    assert_eq!(cache.lookups.load(Ordering::Relaxed), 2);
}

#[test]
fn caller_runtime_shutdown_preserves_slot_through_reaping() {
    use std::{
        future::Future,
        pin::pin,
        task::{Context, Poll, Waker},
    };
    use tokio::runtime::Builder;

    let fixture = Fixture::new("exec /bin/sleep 30");
    let stockfish = fixture.stockfish();
    let runtime = Builder::new_current_thread().enable_all().build().unwrap();
    let old_pid = runtime.block_on(async {
        let service = stockfish.clone();
        tokio::spawn(async move { service.analyze(start()).await });
        fixture.pid().await
    });
    drop(runtime);

    let replacement = Builder::new_current_thread().enable_all().build().unwrap();
    let (stop, cancelled) = tokio::sync::oneshot::channel();
    let mut work = pin!(stockfish.analyze_until(start(), async {
        let _ = cancelled.await;
    }));
    let admission = {
        let _enter = replacement.enter();
        work.as_mut().poll(&mut Context::from_waker(Waker::noop()))
    };
    match admission {
        Poll::Pending => {
            assert_dead(&old_pid);
            stop.send(()).unwrap();
            assert_eq!(replacement.block_on(work), Err(Error::Cancelled));
        }
        Poll::Ready(result) => assert_eq!(result, Err(Error::Busy)),
    }
    replacement.block_on(timeout_reap(&old_pid));
}

async fn timeout_reap(pid: &str) {
    timeout(Duration::from_secs(2), async {
        while is_alive(pid) {
            sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn timeout_reaps_the_engine() {
    let fixture = Fixture::new("exec /bin/sleep 30");
    let stockfish = fixture.stockfish();
    let result = timeout(Duration::from_secs(7), stockfish.analyze(start()))
        .await
        .unwrap();
    assert_eq!(result, Err(Error::Timeout));
    assert_dead(&fixture.pid().await);
}

#[tokio::test]
async fn malformed_and_incomplete_output_fail_closed() {
    let bad = Fixture::new("printf 'uciok\\n'; exec /bin/sleep 30");
    assert_eq!(bad.stockfish().analyze(start()).await, Err(Error::Protocol));
    assert_dead(&bad.pid().await);

    let engine = Fixture::new(
        r#"printf 'id name Stockfish fixture\nuciok\n'
while IFS= read -r line; do
    case "$line" in
        isready) printf 'readyok\n' ;;
        go*) printf 'info depth 10 multipv 1 score cp 25 pv e2e4\nbestmove e2e4\n' ;;
    esac
done"#,
    );
    assert_eq!(
        engine.stockfish().analyze(start()).await,
        Err(Error::Incomplete)
    );
    assert_dead(&engine.pid().await);
}

#[test]
fn search_progress_does_not_interrupt_scored_lines() {
    let engine = Fixture::new(
        r#"printf 'id name Stockfish fixture
uciok
'
while IFS= read -r line; do
    case "$line" in
        isready) printf 'readyok
' ;;
        go*) printf 'info depth 10 currmove e2e4 currmovenumber 1
info depth 10 multipv 1 score cp 25 pv e2e4
bestmove e2e4
' ;;
    esac
done"#,
    );
    let reply = evaluated(
        &engine.path.join("engine"),
        START,
        json!({
            "coverage": { "kind": "top", "count": 1 }
        }),
    );
    assert_eq!(roots(&reply), HashSet::from(["e2e4"]));
    assert_eq!(reply["lines"][0]["score"]["white"], 25);
}

fn quick_fixture(frames: &str) -> Fixture {
    Fixture::new(&format!(
        r#"printf 'id name Stockfish fixture
uciok
'
while IFS= read -r line; do
    case "$line" in
        isready) printf 'readyok
' ;;
        'go depth 12 movetime 200 nodes 200000')
            cat <<'FRAMES'
{frames}
bestmove g7h8
FRAMES
            ;;
        go*) exit 1 ;;
    esac
done"#
    ))
}

async fn quick(engine: &Stockfish) -> Result<Analysis, Error> {
    engine
        .quick_roots_until(
            THREE_ROOTS.into(),
            Instant::now() + Duration::from_secs(3),
            6..=12,
            std::future::pending(),
        )
        .await
}

#[tokio::test]
async fn quick_roots_use_deepest_exact_complete_frame() {
    let engine = quick_fixture(
        "info depth 6 multipv 1 score cp 20 pv d8g5
info depth 6 multipv 2 score cp 15 pv g7f6
info depth 6 multipv 3 score cp 9 pv g7h8
info depth 7 multipv 1 score cp 37 pv g7f6
info depth 7 multipv 2 score cp 17 pv d8g5
info depth 7 multipv 3 score mate -3 pv g7h8
info depth 8 multipv 1 score cp 40 pv d8g5
info depth 7 multipv 2 score cp 18 pv g7f6
info depth 8 multipv 3 score mate -2 pv g7h8
info depth 9 multipv 1 score cp 42 lowerbound pv g7h8
info depth 9 multipv 2 score cp 18 pv d8g5
info depth 9 multipv 3 score cp 13 pv g7f6
info depth 10 multipv 1 score cp 48 pv g7h8",
    );
    let Analysis::Evaluated { depth, lines, .. } = quick(&engine.stockfish()).await.unwrap() else {
        panic!("nonterminal position did not produce evidence");
    };
    assert_eq!(depth, 7);
    assert_eq!(lines.len(), 3);
    assert_eq!(lines[0].first_move, "g7f6");
    assert_eq!(
        lines[0].score,
        tempo_stockfish_analysis::Score::Centipawns { white: -37 }
    );
    assert_dead(&engine.pid().await);
}

#[tokio::test]
async fn quick_roots_reject_shallow_mixed_depth_missing_or_duplicate_roots() {
    for frame in [
        "info depth 5 multipv 1 score cp 41 pv d8g5
info depth 5 multipv 2 score cp 17 pv g7f6
info depth 5 multipv 3 score cp 13 pv g7h8",
        "info depth 8 multipv 1 score cp 41 pv d8g5
info depth 7 multipv 2 score cp 17 pv g7f6
info depth 8 multipv 3 score cp 13 pv g7h8",
        "info depth 8 multipv 1 score cp 41 pv d8g5
info depth 8 multipv 2 score cp 17 pv g7f6",
        "info depth 8 multipv 1 score cp 41 pv d8g5
info depth 8 multipv 2 score cp 17 pv d8g5
info depth 8 multipv 3 score cp 13 pv g7h8",
    ] {
        let engine = quick_fixture(frame);
        assert_eq!(quick(&engine.stockfish()).await, Err(Error::Incomplete));
        assert_dead(&engine.pid().await);
    }
}

#[tokio::test]
async fn quick_roots_share_the_physical_slot_and_reap_on_deadline() {
    let engine = Fixture::new("exec /bin/sleep 30");
    let stockfish = engine.stockfish();
    let other_caller = stockfish.clone();
    let work = tokio::spawn(async move { quick(&other_caller).await });
    let pid = engine.pid().await;
    assert_eq!(stockfish.analyze(start()).await, Err(Error::Busy));
    assert_eq!(work.await.unwrap(), Err(Error::Timeout));
    assert_dead(&pid);
}

#[tokio::test]
async fn quick_pair_uses_one_process_and_holds_slot_through_second_search_cancellation() {
    let fixture = Fixture::new(
        r#"printf '%s\n' "$$" >> "${0%/*}/starts"
printf 'id name Stockfish fixture\nuciok\n'
while IFS= read -r line; do
    case "$line" in
        isready) printf 'readyok\n' ;;
        ucinewgame) next=1 ;;
        go*)
            if [ "$next" = 1 ]; then
                printf '%s\n' "$$" > "${0%/*}/second"
                exec /bin/sleep 30
            fi
            printf 'info depth 6 multipv 1 score cp 20 pv d8g5\n'
            printf 'info depth 6 multipv 2 score cp 15 pv g7f6\n'
            printf 'info depth 6 multipv 3 score cp 9 pv g7h8\n'
            printf 'bestmove d8g5\n'
            ;;
    esac
done"#,
    );
    let stockfish = fixture.stockfish();
    let worker = stockfish.clone();
    let (stop, cancelled) = tokio::sync::oneshot::channel();
    let pair = tokio::spawn(async move {
        worker
            .quick_root_pair_until(
                [THREE_ROOTS.into(), THREE_ROOTS.into()],
                Instant::now() + Duration::from_secs(3),
                6..=12,
                async { cancelled.await.unwrap() },
            )
            .await
    });
    let first_pid = fixture.pid().await;
    let second_pid = timeout(Duration::from_secs(2), async {
        loop {
            if let Ok(contents) = fs::read_to_string(fixture.path.join("second"))
                && !contents.trim().is_empty()
            {
                break contents.trim().to_string();
            }
            sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    assert_eq!(
        second_pid, first_pid,
        "Both searches must use the same engine"
    );
    assert_eq!(
        fs::read_to_string(fixture.path.join("starts"))
            .unwrap()
            .lines()
            .count(),
        1
    );
    assert_eq!(quick(&stockfish).await, Err(Error::Busy));
    stop.send(()).unwrap();
    assert_eq!(pair.await.unwrap(), Err(Error::Cancelled));
    assert_dead(&first_pid);
    assert!(matches!(
        quick(&stockfish).await,
        Ok(Analysis::Evaluated { depth: 6, .. })
    ));
}

fn start() -> Request {
    Request {
        fen: START.to_string(),
        options: Options::default(),
    }
}

fn is_alive(pid: &str) -> bool {
    Command::new("/bin/kill")
        .args(["-0", pid])
        .stderr(Stdio::null())
        .status()
        .unwrap()
        .success()
}

fn assert_dead(pid: &str) {
    assert!(!is_alive(pid), "engine {pid} survived its request");
}

struct Fixture {
    path: PathBuf,
}

impl Fixture {
    fn new(body: &str) -> Self {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let path = env::temp_dir().join(format!(
            "tempo-stockfish-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir(&path).unwrap();
        let executable = path.join("engine");
        fs::write(
            &executable,
            format!("#!/bin/sh\nprintf '%s\\n' \"$$\" > \"${{0%/*}}/pid\"\n{body}\n"),
        )
        .unwrap();
        fs::set_permissions(&executable, fs::Permissions::from_mode(0o700)).unwrap();
        Self { path }
    }

    fn stockfish(&self) -> Stockfish {
        Stockfish::new(self.path.join("engine"))
    }

    async fn pid(&self) -> String {
        timeout(Duration::from_secs(2), async {
            loop {
                if let Ok(pid) = fs::read_to_string(self.path.join("pid"))
                    && let Ok(pid) = pid.trim().parse::<u32>()
                {
                    break pid.to_string();
                }
                sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap()
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

#[tokio::test]
async fn progressive_roots_publish_complete_even_depths_from_one_search() {
    let fixture = Fixture::new(r#"printf 'id name Stockfish progressive fixture\nuciok\n'
while IFS= read -r line; do
    case "$line" in
        isready) printf 'readyok\n' ;;
        go*)
            printf '%s\n' "$line" >> "${0%/*}/commands"
            for depth in 8 9 10 12 14 16 18 20; do
                printf 'info depth %s multipv 1 score cp %s pv d8g5\n' "$depth" "$depth"
                printf 'info depth %s multipv 2 score cp 15 pv g7f6\n' "$depth"
                printf 'info depth %s multipv 3 score cp 9 pv g7h8\n' "$depth"
                if [ "$depth" = 8 ]; then
                    while [ ! -f "${0%/*}/continue" ]; do /bin/sleep .01; done
                fi
            done
            printf 'bestmove d8g5\n'
            ;;
    esac
done"#);
    let stockfish = fixture.stockfish();
    let (sender, mut frames) = tokio::sync::mpsc::channel(6);
    let engine = stockfish.clone();
    let work = tokio::spawn(async move {
        engine.score_roots_until(THREE_ROOTS.into(), 20, Instant::now() + Duration::from_secs(5),
            sender, std::future::pending()).await
    });
    let first = timeout(Duration::from_secs(2), frames.recv()).await.unwrap().unwrap();
    let check = |frame: Analysis, expected| {
        let Analysis::Evaluated { depth, lines, .. } = frame else { panic!("Expected evaluated frame"); };
        assert_eq!(depth, expected);
        assert_eq!(lines.len(), 3);
        assert_eq!(lines[0].score, tempo_stockfish_analysis::Score::Centipawns { white: -i32::from(depth) });
    };
    check(first, 8);
    assert!(!work.is_finished());
    fs::write(fixture.path.join("continue"), "").unwrap();
    for depth in [10, 12, 14, 16, 18] {
        check(timeout(Duration::from_secs(2), frames.recv()).await.unwrap().unwrap(), depth);
    }
    check(work.await.unwrap().unwrap(), 20);
    assert_eq!(fs::read_to_string(fixture.path.join("commands")).unwrap(), "go depth 20\n");
}
