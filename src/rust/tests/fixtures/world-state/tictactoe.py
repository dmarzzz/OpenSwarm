"""tictactoe: the world state record's test world (OpenSwarm #8 A12). Two agents take turns marking a 3x3 board;
agent-1 plays x, agent-2 plays o. A won or drawn game scores and the board clears for the next one, so a short run
holds many moves. The world keeps a state record: `state()` is the board row by row, whose turn it is, the games
played and the wins; `diff()` is the merge patch one mark made.

    {"a": "mark", "cell": 0..8}      cell = 3 * row + column

The scripted stub marks the first empty cell when it is the agent's turn and waits otherwise.
"""

from openswarm import world as w

LINES = ((0, 1, 2), (3, 4, 5), (6, 7, 8), (0, 3, 6), (1, 4, 7), (2, 5, 8), (0, 4, 8), (2, 4, 6))


class TicTacToe(w.World):
    name = "tictactoe"
    unit = "wins"
    budget = {"actions": 400, "perSecond": 10, "burst": 5}

    def setup(self):
        if len(self.eng.agents) != 2:
            raise ValueError("tictactoe is a game of two agents")
        self.marks = {self.eng.agents[0]: "x", self.eng.agents[1]: "o"}
        self.cells = ["."] * 9
        self.turn = "x"
        self.games = 0
        self.wins = {a: 0 for a in self.eng.agents}
        self.changed = None

    def rows(self):
        return {str(r): "".join(self.cells[3 * r : 3 * r + 3]) for r in range(3)}

    def act(self, t, agent, action, body):
        if action != "mark":
            return False, "the only action is mark"
        cell = body.get("cell")
        if isinstance(cell, bool) or not isinstance(cell, int) or not 0 <= cell <= 8:
            return False, '"cell" must be a whole number from 0 to 8'
        mark = self.marks[agent]
        if mark != self.turn:
            return False, "it is not your turn"
        if self.cells[cell] != ".":
            return False, "that cell is taken"
        self.cells[cell] = mark
        patch = {"rows": {str(cell // 3): "".join(self.cells[3 * (cell // 3) : 3 * (cell // 3) + 3])}}
        won = any(all(self.cells[i] == mark for i in line) for line in LINES)
        if won or "." not in self.cells:
            self.games += 1
            if won:
                self.wins[agent] += 1
            self.cells = ["."] * 9
            patch = {"rows": self.rows(), "games": self.games, "wins": dict(self.wins)}
            self.eng.score_events()
        self.turn = "o" if self.turn == "x" else "x"
        patch["turn"] = self.turn
        self.changed = patch
        self.eng.post(agent, "mark", f"marks {cell}", {"cell": cell, "won": won}, wake=[("*", "board")])
        return True, {"cell": cell, "won": won}

    def state(self):
        return {"rows": self.rows(), "turn": self.turn, "games": self.games, "wins": dict(self.wins)}

    def diff(self):
        patch, self.changed = self.changed, None
        return patch

    def view(self, agent, t):
        return {"rows": self.rows(), "mark": self.marks[agent], "turn": self.turn, "games": self.games}

    def scores(self):
        return dict(self.wins)

    def stub_move(self, agent, view, policy):
        if view.get("turn") != view.get("mark"):
            return None
        cells = "".join(view["rows"][str(r)] for r in range(3))
        return {"a": "mark", "cell": cells.index(".")} if "." in cells else None

    def rules(self):
        return "Tic-tac-toe, again and again: mark an empty cell when it is your turn. Three in a row wins a game."

    def actions(self):
        return {"mark": '{"a":"mark","cell":C} marks cell C (0 to 8, 3 * row + column) on your turn'}
