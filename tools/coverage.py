"""Batch forecast. Input is an immutable Openings snapshot; no Tempo database access."""
import contextlib
import heapq
import itertools
import json
import math
import pathlib
import signal
import sys
import types

import chess

MODEL = "maia3-5m-1500-history-v1"

if __name__ == "__main__" and len(sys.argv) > 3:
    model = types.ModuleType("maia_model")
    exec(compile(sys.argv[3], "<embedded Maia model>", "exec"), vars(model))
else:
    import maia_model as model


def forecast(data, predict, limit=3000):
    start = chess.Board(data["route"]["fen"])
    for move in data["route"]["moves"]:
        start.push_uci(move)
    learner = data["color"] == "white"
    horizon = data["through"]
    if start.fullmove_number > horizon or (start.fullmove_number == horizon and learner and not start.turn):
        raise ValueError("Choose a horizon that includes another move of yours")
    cards = {model.key(chess.Board(card["fen"])): card for card in data["cards"]}
    shared = {model.key(chess.Board(fen)) for fen in data.get("shared", [])}
    local = {model.key(chess.Board(fen)) for fen in data.get("local", [])}
    sequence = itertools.count()
    pending = [(-1., next(sequence), (), (), data.get("variant_owned", False))]
    gaps, reach, completed = {}, {}, {}
    ended = conflict = 0.
    for _ in range(limit):
        if not pending:
            break
        negative, _, line, path, variant_owned = heapq.heappop(pending)
        board = start.copy()
        for move in line:
            board.push_uci(move)
        position = model.key(board)
        if position in shared:
            variant_owned = False
        elif position in local:
            variant_owned = True
        mass = -negative
        if board.is_game_over():
            ended += mass
            continue
        if board.turn == learner:
            card = cards.get(position)
            if card is None:
                identity = (position, variant_owned)
                gap = gaps.get(identity)
                if gap is None:
                    gap = dict(fen=board.fen(), moves=line, probability=mass)
                    if variant_owned:
                        gap["variant_owned"] = True
                    gaps[identity] = gap
                else:
                    # Each search node has a unique move suffix from the root.
                    gap.setdefault("alternate_routes", []).append(line)
                    gap["probability"] += mass
                continue
            if card["quarantined"] or len(card["answers"]) != 1:
                conflict += mass
                continue
            identity = card["id"]
            if identity not in path:
                reach[identity] = reach.get(identity, 0.) + mass
                path = (*path, identity)
            if board.fullmove_number == horizon:
                completed[path] = completed.get(path, 0.) + mass
                continue
            choices = {card["answers"][0]: 1.}
        else:
            choices = predict(board)
            if (set(choices) != {m.uci() for m in board.legal_moves}
                    or not all(math.isfinite(v) and v >= 0 for v in choices.values())
                    or not math.isclose(sum(choices.values()), 1.)):
                raise ValueError("Incomplete legal move distribution")
        for move, probability in choices.items():
            if probability > 0:
                heapq.heappush(pending, (-mass * probability, next(sequence), (*line, move), path, variant_owned))
    return dict(gaps=sorted(gaps.values(), key=lambda gap: -gap["probability"]),
                reach=reach, paths=list(completed.items()), ended=ended, conflict=conflict,
                unresolved=conflict + sum(-entry[0] for entry in pending))


if __name__ == "__main__":
    signal.alarm(300)
    root = pathlib.Path(sys.argv[1])
    request = json.load(sys.stdin)
    with model.model_slot(root), contextlib.redirect_stdout(sys.stderr):
        report = forecast(request, model.maia(root, json.loads(sys.argv[2]) if len(sys.argv) > 2 else None))
    report["model"] = MODEL
    print(json.dumps(report, allow_nan=False))
