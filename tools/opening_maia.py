"""Serve one move distribution without modifying the shared forecast cache."""
import contextlib
import json
import pathlib
import signal
import sys
import types

import chess


if __name__ == "__main__":
    signal.alarm(8)
    root = pathlib.Path(sys.argv[1])
    model = types.ModuleType("maia_model")
    exec(compile(sys.argv[2], "<embedded Maia model>", "exec"), vars(model))
    policy = json.loads(sys.argv[3])
    route = json.load(sys.stdin)
    board = chess.Board(route["fen"])
    for move in route["moves"]:
        board.push_uci(move)
    with contextlib.redirect_stdout(sys.stderr):
        results = model.single_position(root, policy, board)
    print(json.dumps(results, allow_nan=False))
