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


class PathFrontier:
    """Visit the most probable remaining path with its exact board history."""

    def __init__(self, start, state, limit):
        self.start = start
        self.limit = limit
        self.sequence = itertools.count()
        self.pending = []
        self.push(1., (), state)

    def push(self, mass, line, state):
        heapq.heappush(self.pending, (-mass, next(self.sequence), line, state))

    def __iter__(self):
        for _ in range(self.limit):
            if not self.pending:
                break
            negative, _, line, state = heapq.heappop(self.pending)
            board = self.start.copy()
            for move in line:
                board.push_uci(move)
            yield -negative, line, board, state

    def unresolved(self):
        return sum(-entry[0] for entry in self.pending)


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
    frontier = PathFrontier(start, ((), data.get("variant_owned", False)), limit)
    gaps, reach, completed = {}, {}, {}
    ended = conflict = 0.
    for mass, line, board, (path, variant_owned) in frontier:
        position = model.key(board)
        if position in shared:
            variant_owned = False
        elif position in local:
            variant_owned = True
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
                frontier.push(mass * probability, (*line, move), (path, variant_owned))
    return dict(gaps=sorted(gaps.values(), key=lambda gap: -gap["probability"]),
                reach=reach, paths=list(completed.items()), ended=ended, conflict=conflict,
                unresolved=conflict + frontier.unresolved())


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
    empty = frozenset()
    frontier = PathFrontier(chess.Board(), (frozenset(range(data["target_count"])), empty, False), limit)
    totals = dict(covered=0., open=0., outside=0., ended=0., unresolved=0.)
    gaps = []
    for mass, line, board, (active, previous, declined) in frontier:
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
                # Only suppress a missing reply. A transposed reply still counts.
                if declined and not held & active:
                    totals["outside"] += mass
                    continue
                cut = [move for move, (all_marked, marked) in excluded.items()
                       if all_marked or active and active <= marked]
                outside_mass = 0.
                if cut:
                    chances = distribution(board, predict)
                    outside_mass = mass * min(1., sum(chances[move] for move in cut))
                    totals["outside"] += outside_mass
                residual = mass - outside_mass
                outcome = "unresolved" if held & active else "open"
                totals[outcome] += residual
                if outcome == "open" and residual > 0:
                    gaps.append(dict(moves=line, probability=residual))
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
                live = active - marked
                if board.turn == learner:
                    state = (live, live & authored[move], False)
                else:
                    state = (live, empty, bool(previous) and previous <= marked)
                frontier.push(weight, (*line, move), state)
    totals["unresolved"] += frontier.unresolved()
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
