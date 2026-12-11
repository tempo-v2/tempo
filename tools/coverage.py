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


def distribution(board, predict):
    choices = predict(board)
    if (set(choices) != {m.uci() for m in board.legal_moves}
            or not all(math.isfinite(v) and v >= 0 for v in choices.values())
            or not math.isclose(sum(choices.values()), 1.)):
        raise ValueError("Incomplete legal move distribution")
    return choices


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
            choices = distribution(board, predict)
        for move, probability in choices.items():
            if probability > 0:
                heapq.heappush(pending, (-mass * probability, next(sequence), (*line, move), path, variant_owned))
    return dict(gaps=sorted(gaps.values(), key=lambda gap: -gap["probability"]),
                reach=reach, paths=list(completed.items()), ended=ended, conflict=conflict,
                unresolved=conflict + sum(-entry[0] for entry in pending))


def combined_forecast(data, predict, limit=3000):
    """Each encountered path contributes mass to one terminal outcome.

    The opening snapshot already contains the union and scoped mark decisions.
    Keep full paths since Maia uses history even when positions transpose.
    """
    learner = data["color"] == "white"
    horizon = data["through"]
    rules = {}
    for position, rule in data["rules"].items():
        authored = {move: frozenset(owners) for move, owners in rule["authored"].items()}
        excluded = {move: (mark["all"], frozenset(mark["targets"])) for move, mark in rule["excluded"].items()}
        rules[position] = (authored, frozenset(rule["held"]), excluded)
    sequence = itertools.count()
    active = frozenset(range(data["target_count"]))
    empty = frozenset()
    pending = [(-1., next(sequence), (), active)]
    totals = dict(covered=0., open=0., outside=0., ended=0., unresolved=0.)
    gaps = []
    for _ in range(limit):
        if not pending:
            break
        negative, _, line, active = heapq.heappop(pending)
        board = chess.Board()
        for move in line:
            board.push_uci(move)
        mass = -negative
        authored, held, excluded = rules.get(model.key(board), ({}, empty, {}))
        if board.is_game_over():
            totals["ended"] += mass
            continue
        if board.turn == learner:
            replies = []
            for move, owners in authored.items():
                all_marked, marked = excluded.get(move, (False, empty))
                if active & owners and (all_marked or active <= marked or active & (owners - marked)):
                    replies.append(move)
            if not replies:
                outside = any(all_marked or active and active <= marked for all_marked, marked in excluded.values())
                outcome = "outside" if outside else "unresolved" if held & active else "open"
                totals[outcome] += mass
                if outcome == "open":
                    gaps.append(dict(moves=line, probability=mass))
                continue
            if len(replies) == 1:
                choices = {replies[0]: 1.}
            else:
                chances = distribution(board, predict)
                total = sum(chances[reply] for reply in replies)
                choices = {reply: chances[reply] / total if total else 1. / len(replies) for reply in replies}
        else:
            choices = distribution(board, predict)
        for move, probability in choices.items():
            if probability <= 0:
                continue
            weight = mass * probability
            all_marked, marked = excluded.get(move, (False, empty))
            if all_marked or active and active <= marked:
                totals["outside"] += weight
            elif board.turn == learner and board.fullmove_number == horizon:
                totals["covered"] += weight
            else:
                heapq.heappush(pending, (-weight, next(sequence), (*line, move), active - marked))
    totals["unresolved"] += sum(-entry[0] for entry in pending)
    return dict(totals=totals, gaps=gaps)


if __name__ == "__main__":
    signal.alarm(300)
    root = pathlib.Path(sys.argv[1])
    request = json.load(sys.stdin)
    with model.model_slot(root), contextlib.redirect_stdout(sys.stderr):
        predict = model.maia(root, json.loads(sys.argv[2]) if len(sys.argv) > 2 else None)
        if "combined" in request:
            report = {"sides": {color["color"]: combined_forecast(color, predict) for color in request["combined"]}}
        else:
            report = forecast(request, predict)
    report["model"] = MODEL
    print(json.dumps(report, allow_nan=False))
