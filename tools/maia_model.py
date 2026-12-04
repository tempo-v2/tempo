"""Model admission, verified weights, move probabilities, and published cache format."""
import contextlib
import fcntl
import hashlib
import json
import os
import pathlib
import sqlite3

@contextlib.contextmanager
def model_slot(root):
    """Keep one physical model active across both service processes."""
    fd = os.open(root / ".model.lock", os.O_RDWR | os.O_CREAT | os.O_NOFOLLOW, 0o600)
    try:
        try:
            fcntl.flock(fd, fcntl.LOCK_EX | fcntl.LOCK_NB)
        except BlockingIOError:
            raise SystemExit(75) from None
        yield
    finally:
        os.close(fd)


def key(board):
    return " ".join(board.fen().split()[:4])


def recent_positions(board, count):
    """Current position and its predecessors, oldest first, without changing board."""
    recent = board.copy(stack=count - 1)
    positions = [recent.copy(stack=False)]
    while recent.move_stack:
        recent.pop()
        positions.append(recent.copy(stack=False))
    return positions[::-1]


def maia_predictor(root, policy):
    import torch
    from maia3.dataset import get_historical_tokens, tokenize_board
    from maia3.uci import load_model, parse_args
    from maia3.utils import get_all_possible_moves, mirror_move

    weights = root / "weights" / "maia3-5m.pt"
    if hashlib.sha256(weights.read_bytes()).hexdigest() != policy["weights_sha256"]:
        raise ValueError("Maia-3 5M weights failed verification")
    torch.set_num_threads(2)
    cfg = parse_args(["--model", "5m", "--device", "cpu", "--checkpoint-path", str(weights)])
    network = load_model(cfg)
    if cfg.history != policy["history"]:
        raise ValueError("Incompatible saved-policy history length")
    ratings = torch.tensor([policy["rating"]])
    indices = {move: index for index, move in enumerate(get_all_possible_moves())}

    def predict(board):
        positions = recent_positions(board, cfg.history)
        moves = sorted(move.uci() for move in board.legal_moves)
        legal = [indices[move if board.turn else mirror_move(move)] for move in moves]
        with torch.inference_mode():
            tokens = get_historical_tokens([tokenize_board(pos) for pos in positions], cfg, 0., 0., 0., 0.)
            logits, _, _ = network(tokens.unsqueeze(0), ratings, ratings)
            probabilities = torch.softmax(logits[0, legal].double(), dim=0).tolist()
        return dict(zip(moves, probabilities))
    return predict


def maia(root, policy=None):
    # Direct source runs use the same contract embedded by the service.
    if policy is None:
        policy = json.loads(pathlib.Path(__file__).with_name("saved_maia_policy.json").read_text())

    infer = maia_predictor(root, policy)
    cache = sqlite3.connect(root / policy["cache"])
    cache.execute(policy["schema"])

    def predict(board):
        positions = recent_positions(board, policy["history"])
        history = "|".join(key(position) for position in positions)
        row = cache.execute(policy["lookup"], (history,)).fetchone()
        if row:
            return json.loads(row[0])
        distribution = infer(board)
        cache.execute(policy["publish"], (history, json.dumps(distribution)))
        cache.commit()
        return distribution
    return predict


def read_saved(root, policy, board):
    positions = recent_positions(board, policy["history"])
    history = "|".join(key(position) for position in positions)
    try:
        uri = (root / policy["cache"]).as_uri() + "?mode=ro"
        with contextlib.closing(sqlite3.connect(uri, uri=True, timeout=0)) as cache:
            row = cache.execute(policy["lookup"], (history,)).fetchone()
            if row:
                return json.loads(row[0])
    except (sqlite3.Error, ValueError):
        pass
    return None


def single_position(root, policy, board):
    saved = read_saved(root, policy, board)
    if saved is not None:
        return saved
    with model_slot(root):
        return maia_predictor(root, policy)(board)
