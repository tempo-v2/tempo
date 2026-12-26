"""Coverage arithmetic with explicit conditional opponent distributions."""
import json
import unittest
import chess
from coverage import combined_forecast, forecast
from maia_model import key, recent_positions


class CoverageTest(unittest.TestCase):
    def test_combined_coverage_weights_each_distinct_reply_and_keeps_outside_mass(self):
        start = chess.Board()
        root = dict(authored={"e2e4": [0, 2], "d2d4": [1]}, held=[], excluded={})
        data = dict(color="white", through=1, target_count=3, rules={key(start): root})

        def predict(board):
            return {move.uci(): {"e2e4": .3, "d2d4": .2, "g1f3": .5}.get(move.uci(), 0.) for move in board.legal_moves}

        root["excluded"]["e2e4"] = dict(all=False, targets=[0])
        self.assertEqual(combined_forecast(data, predict)["totals"]["covered"], 1.)
        root["excluded"]["e2e4"] = dict(all=True, targets=[])
        totals = combined_forecast(data, predict)["totals"]
        self.assertAlmostEqual(totals["outside"], .6)
        self.assertAlmostEqual(totals["covered"], .4)
        self.assertAlmostEqual(sum(totals.values()), 1.)

    def test_opponent_edge_mark_changes_only_contributing_scope(self):
        start = chess.Board()
        after_e4 = start.copy()
        after_e4.push_san("e4")
        root = dict(authored={}, held=[], excluded={"e2e4": dict(all=False, targets=[0])})
        rules = {key(start): root, key(after_e4): dict(authored={"c7c5": [0, 1]}, held=[], excluded={})}
        data = dict(color="black", through=1, target_count=2, rules=rules)
        predict = lambda board: {move.uci(): float(move.uci() == "e2e4") for move in board.legal_moves}
        self.assertEqual(combined_forecast(data, predict)["totals"]["covered"], 1.)
        rules[key(after_e4)]["authored"]["c7c5"] = [0]
        report = combined_forecast(data, predict)
        self.assertEqual(report["totals"]["open"], 1.)
        self.assertEqual(report["gaps"], [{"moves": ("e2e4",), "probability": 1.}])
        root["excluded"]["e2e4"]["targets"].append(1)
        self.assertEqual(combined_forecast(data, predict)["totals"]["outside"], 1.)

    def test_london_exclusion_tracks_nf6_contributors(self):
        board = chess.Board()
        rules = {}
        for move in ("d2d4", "g8f6", "c1f4"):
            rules[key(board)] = dict(authored={}, held=[], excluded={})
            if move == "g8f6":
                owners = [0]
                rules[key(board)]["authored"][move] = owners
            if move == "c1f4":
                targets = [1]
                rules[key(board)]["excluded"][move] = dict(all=False, targets=targets)
            board.push_uci(move)
        data = dict(color="black", through=2, target_count=3, rules=rules)
        def predict(position):
            wanted = "d2d4" if not position.move_stack else "c1f4"
            return {m.uci(): float(m.uci() == wanted) for m in position.legal_moves}
        self.assertEqual(combined_forecast(data, predict)["totals"]["open"], 1.)
        targets.append(0)
        report = combined_forecast(data, predict)
        self.assertEqual(report["totals"]["outside"], 1.)
        self.assertEqual(report["gaps"], [])
        owners.append(2)
        self.assertEqual(combined_forecast(data, predict)["totals"]["open"], 1.)
        rules[key(board)] = dict(authored={"d7d5": [2]}, held=[], excluded={})
        self.assertEqual(combined_forecast(data, predict)["totals"]["covered"], 1.)

    def test_missing_learner_mark_accounts_for_only_the_exact_edge(self):
        start = chess.Board()
        rule = dict(authored={}, held=[], excluded={"a2a3": dict(all=True, targets=[])})
        data = dict(color="white", through=2, target_count=1, rules={key(start): rule})
        predict = lambda board: {move.uci(): {"a2a3": .15, "e2e4": .85}.get(move.uci(), 0.) for move in board.legal_moves}
        report = combined_forecast(data, predict)
        self.assertAlmostEqual(report["totals"]["outside"], .15)
        self.assertAlmostEqual(report["totals"]["open"], .85)
        self.assertEqual(report["gaps"], [{"moves": (), "probability": .85}])

    def test_transposed_first_gap_and_studied_paths(self):
        start = chess.Board()
        cards = []

        def response(moves, identity, answer):
            board = start.copy()
            for move in moves:
                board.push_uci(move)
            cards.append(dict(fen=board.fen(), id=identity, answers=[answer], quarantined=False))

        response(["g1f3"], "nf3", "d7d5")
        response(["g2g3"], "g3", "d7d5")
        data = dict(route=dict(fen=start.fen(), moves=[]), color="black", through=2, cards=cards)

        def predict(board):
            moves = {m.uci(): 0. for m in board.legal_moves}
            if not board.move_stack:
                moves.update(g1f3=.3, g2g3=.7)
            else:
                moves["g2g3" if board.piece_at(chess.F3) else "g1f3"] = 1.
            return moves

        report = json.loads(json.dumps(forecast(data, predict)))
        gap, = report["gaps"]
        self.assertEqual(gap["probability"], 1.)
        self.assertEqual(gap["moves"], ["g2g3", "d7d5", "g1f3"])
        self.assertEqual(gap.get("alternate_routes"), [["g1f3", "d7d5", "g2g3"]])
        bounded = forecast(data, predict, limit=4)
        gap, = bounded["gaps"]
        self.assertEqual(gap["probability"], .7)
        self.assertEqual(gap.get("alternate_routes", []), [])
        self.assertEqual(bounded["unresolved"], .3)
        response(["g1f3", "d7d5", "g2g3"], "shared", "g8f6")
        report = forecast(data, predict)
        self.assertEqual(report["reach"]["shared"], 1.)
        self.assertEqual(dict(report["paths"]), {("g3", "shared"): .7, ("nf3", "shared"): .3})
        bounded = forecast(data, predict, limit=4)
        self.assertAlmostEqual(sum(m for _, m in bounded["paths"]) + bounded["unresolved"], 1.)

    def test_variant_forecast_keeps_shared_philidor_and_finds_ruy_gap(self):
        root = chess.Board()

        def reply(san, answer):
            board = root.copy()
            for move in san.split():
                board.push_san(move)
            return dict(fen=board.fen(), id=answer, answers=[answer], quarantined=False)

        cards = [
            reply("", "e2e4"), reply("e4 e5", "g1f3"),
            reply("e4 e5 Nf3 d6", "d2d4"),
            reply("e4 e5 Nf3 Nc6", "f1b5")
        ]
        data = dict(route=dict(fen=root.fen(), moves=[]), color="white",
                    through=3, cards=cards, local=[cards[-1]["fen"]])
        def predict(board):
            moves = dict.fromkeys((move.uci() for move in board.legal_moves), 0.)
            if len(board.move_stack) == 1:
                moves["e7e5"] = 1.
            else:
                moves.update(d7d6=.4, b8c6=.6)
            return moves

        result = forecast(data, predict)
        self.assertEqual(result["gaps"], [])
        self.assertEqual(result["reach"]["d2d4"], .4)
        self.assertEqual(result["reach"]["f1b5"], .6)
        data["through"] = 4
        def through_four(board):
            if len(board.move_stack) < 5:
                return predict(board)
            moves = dict.fromkeys((move.uci() for move in board.legal_moves), 0.)
            moves["a7a6" if board.piece_at(chess.B5) else "e5d4"] = 1.
            return moves
        result = forecast(data, through_four)
        self.assertEqual(
            {tuple(gap["moves"]): gap.get("variant_owned", False) for gap in result["gaps"]},
            {
                ("e2e4","e7e5","g1f3","b8c6","f1b5","a7a6"): True,
                ("e2e4","e7e5","g1f3","d7d6","d2d4","e5d4"): False,
            },
        )

    def test_transposition_from_shared_to_local_endpoint(self):
        root = chess.Board()

        def position(sans):
            board = root.copy()
            for move in sans.split():
                board.push_san(move)
            return board

        shared = position("Nf3 d5 g3")
        endpoint = position("Nf3 c5 g3 d5")
        data = dict(
            route=dict(fen=root.fen(), moves=["g1f3", "d7d5", "g2g3"]),
            color="white", through=3, cards=[],
            shared=[shared.fen()], local=[endpoint.fen()],
        )

        def reply_from(start, reply):
            def predict(board):
                self.assertEqual(key(board), key(start))
                return {move.uci(): float(move.uci() == reply) for move in board.legal_moves}
            return predict

        gap, = forecast(data, reply_from(shared, "c7c5"))["gaps"]
        self.assertEqual(tuple(gap["moves"]), ("c7c5",))
        self.assertEqual(key(chess.Board(gap["fen"])), key(endpoint))
        self.assertTrue(gap.get("variant_owned", False))

        # The reverse traversal enters shared coverage even if both indexes
        # contain its endpoint.
        local = position("Nf3 c5 g3")
        data["route"]["moves"] = ["g1f3", "c7c5", "g2g3"]
        data["shared"] = [endpoint.fen()]
        data["local"].append(local.fen())
        gap, = forecast(data, reply_from(local, "d7d5"))["gaps"]
        self.assertEqual(tuple(gap["moves"]), ("d7d5",))
        self.assertFalse(gap.get("variant_owned", False))

    def test_prediction_history_distinguishes_transpositions(self):
        def play(moves):
            board = chess.Board()
            for move in moves:
                board.push_uci(move)
            return board

        left = play(["g1f3", "d7d5", "g2g3"])
        right = play(["g2g3", "d7d5", "g1f3"])
        self.assertEqual(key(left), key(right))
        self.assertNotEqual(
            [key(position) for position in recent_positions(left, 8)],
            [key(position) for position in recent_positions(right, 8)],
        )
        self.assertEqual(
            [key(position) for position in recent_positions(left, 2)],
            [key(play(["g1f3", "d7d5"])), key(left)],
        )
        self.assertEqual(len(left.move_stack), 3)

    def test_retreat_uses_conditional_move_probability(self):
        board = chess.Board()
        board.push_san("e4")
        card = board.copy()
        card.push_san("Nc6")
        data = dict(route=dict(fen=chess.STARTING_FEN, moves=["e2e4"]),
                    color="white", through=3,
                    cards=[dict(fen=card.fen(), id="nf3", answers=["g1f3"], quarantined=False)])

        def predict(position):
            moves = dict.fromkeys((move.uci() for move in position.legal_moves), 0.)
            if len(position.move_stack) == 1:
                moves.update(b8c6=.2, e7e5=.8)
            else:
                moves.update(c6b8=.1, e7e5=.9)
            return moves

        report = forecast(data, predict)
        gaps = {tuple(gap["moves"]): gap["probability"] for gap in report["gaps"]}
        self.assertAlmostEqual(gaps["b8c6", "g1f3", "c6b8"], .02)
        self.assertAlmostEqual(sum(gaps.values()) + report["unresolved"], 1.)

    def test_white_horizon_conflict_and_terminal(self):
        board = chess.Board()
        data = dict(route=dict(fen=board.fen(), moves=[]), color="white", through=1,
                    cards=[dict(fen=board.fen(), id="e4", answers=["e2e4"], quarantined=False)])
        no_opponent = lambda board: self.fail("unexpected opponent turn")
        self.assertEqual(forecast(data, no_opponent)["paths"], [(("e4",), 1.)])
        data["cards"][0]["quarantined"] = True
        self.assertEqual(forecast(data, no_opponent)["conflict"], 1.)
        data["route"]["fen"] = "7k/6Q1/5K2/8/8/8/8/8 b - - 0 1"
        data["through"] = 2
        self.assertEqual(forecast(data, no_opponent)["ended"], 1.)


if __name__ == "__main__":
    unittest.main()
