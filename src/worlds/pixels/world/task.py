"""pixels: agents paint a target picture on a pixel board, together on one shared board or alone on a board each.

The first task bundle (harness/tasks/BUNDLES.md). Parameters (game.params, an arm's params.game.params):
    size     the board is size x size (default 32)
    shared   true: one board for every agent (arm `together`, with teams 1xN and the team channel);
             false: a board each (arm `alone`, no messages)

Every agent sees the target picture and the board it paints on, and paints one cell at a time:
    {"a": "paint", "x": 0..size-1, "y": 0..size-1, "c": 0..7}

Score: the cells of the board that match the target and were painted last by this agent. Figures (final): picture
match in percent (the shared board, or the mean over every agent's board), overwrites per agent (a paint over a cell
another agent had painted), paints, match per paint.

OpenSwarm parameter (the lab's value as default, so an unset game is the lab's byte for byte):
    hintCells   wrong cells each view lists as `someWrongCells` (8); 0 leaves agents to compare target and board
                themselves (the scripted stub then has nothing to play)
"""
from openswarm import world as labtask

PALETTE = ['#ffffff', '#8ecae6', '#ffb703', '#2a9d8f', '#9b2226', '#e9d8a6', '#023047', '#1d1d1f']
NAMES = ['blank', 'sky', 'sun', 'grass', 'roof', 'wall', 'door', 'ink']


def picture(n):
    """The target: a house under the sun on a field, drawn for an n x n board (palette indexes, row by row)."""
    cells = []
    for y in range(n):
        for x in range(n):
            fx, fy = x / float(n), y / float(n)
            c = 1 if fy < 0.69 else 3                                         # sky, then grass
            if (fx - 0.78) ** 2 + (fy - 0.19) ** 2 < 0.016:                    # the sun
                c = 2
            if 0.25 <= fx < 0.63 and 0.44 <= fy < 0.75:                         # the walls
                c = 5
            roof = 0.44 - fy
            if 0 <= roof < 0.19 and abs(fx - 0.44) <= 0.22 - roof:              # the roof
                c = 4
            if 0.38 <= fx < 0.47 and 0.56 <= fy < 0.75:                         # the door
                c = 6
            if 0.50 <= fx < 0.59 and 0.50 <= fy < 0.59:                         # the window
                c = 6
            if fy >= 0.75 and abs(fx - 0.42) < 0.05:                           # the path
                c = 7
            cells.append(c)
    return cells


def enumerate_rows(rows):
    """(row index as text, row) pairs: a state's board keyed by row."""
    return ((str(y), r) for y, r in enumerate(rows))


class Pixels(labtask.World):
    name = 'pixels'
    unit = 'cells'
    defaults = {'size': 32, 'shared': True, 'hintCells': 8}
    budget = {'actions': 60, 'perSecond': 1, 'burst': 3}

    def setup(self):
        n = int(self.p['size'])
        if not 4 <= n <= 64:
            raise ValueError('size must be from 4 to 64')
        self.n = n
        self.shared = bool(self.p['shared'])
        self.target = picture(n)
        names = ['shared'] if self.shared else list(self.eng.agents)
        self.boards = {b: [0] * (n * n) for b in names}
        self.painter = {b: [None] * (n * n) for b in names}
        self.paints = {a: 0 for a in self.eng.agents}
        self.overwrites = {a: 0 for a in self.eng.agents}

    def board_of(self, agent):
        return 'shared' if self.shared else agent

    def frame_id(self, board):
        return 'board' if board == 'shared' else 'board-' + board

    def on_open(self, t):
        self.eng.frame(labtask.grid('target', self.n, self.n, PALETTE, self.target, title='the target picture'))
        for b in self.boards:
            self.show(b)

    def show(self, board):
        title = 'the shared board' if board == 'shared' else 'the board of ' + board
        self.eng.frame(labtask.grid(self.frame_id(board), self.n, self.n, PALETTE, self.boards[board], title=title))

    def act(self, t, agent, action, body):
        if action != 'paint':
            return False, 'the only action is paint'
        x, y, c = body.get('x'), body.get('y'), body.get('c')
        for v, what, top in ((x, 'x', self.n), (y, 'y', self.n), (c, 'c', len(PALETTE))):
            if isinstance(v, bool) or not isinstance(v, int) or not 0 <= v < top:
                return False, '"%s" must be a whole number from 0 to %d' % (what, top - 1)
        b = self.board_of(agent)
        i = y * self.n + x
        before, by = self.boards[b][i], self.painter[b][i]
        if before == c:
            return False, 'that cell is already %s' % NAMES[c]
        if by is not None and by != agent:
            self.overwrites[agent] += 1
        self.boards[b][i] = c
        self.painter[b][i] = agent
        self.paints[agent] += 1
        self._changed = (b, y, agent)
        right = c == self.target[i]
        wake = [('*', 'board')] if self.shared else [(agent, 'mine')]
        self.eng.post(agent, 'paint', 'paints (%d,%d) %s%s' % (x, y, NAMES[c], '' if right else ' (not the target)'),
                      {'x': x, 'y': y, 'c': c, 'board': b, 'right': right, 'over': by if by != agent else None}, wake=wake)
        self.eng.score_events()
        self.show(b)
        return True, {'x': x, 'y': y, 'c': c, 'right': right, 'matchPct': self.match(b)}

    def match(self, board):
        cells = self.boards[board]
        return round(100.0 * sum(1 for i, c in enumerate(cells) if c == self.target[i]) / len(cells), 2)

    def wrong(self, board, agent, k=8):
        """Up to k cells of the board that differ from the target, starting at a place of the agent's own so that
        agents on one board do not all reach for the same cells."""
        if k <= 0:
            return []
        n2 = self.n * self.n
        start = (int(agent.split('-')[-1]) * 97 if agent.split('-')[-1].isdigit() else 0) % n2
        out = []
        for j in range(n2):
            i = (start + j) % n2
            if self.boards[board][i] != self.target[i]:
                out.append([i % self.n, i // self.n, self.target[i]])
                if len(out) >= k:
                    break
        return out

    def rows(self, cells):
        return [''.join(str(c) for c in cells[r * self.n:(r + 1) * self.n]) for r in range(self.n)]

    # ---- OpenSwarm world state record (not in the lab bundle): the boards row by row, keyed by row
    # index so that a paint's diff is one row (src/rust/docs/WORLDS.md, "State record")
    def state(self):
        return {'size': self.n, 'shared': self.shared, 'paints': dict(self.paints),
                'boards': {b: dict(enumerate_rows(self.rows(cells))) for b, cells in self.boards.items()}}

    def diff(self):
        changed, self._changed = getattr(self, '_changed', None), None
        if changed is None:
            return {}
        b, y, agent = changed
        row = ''.join(str(c) for c in self.boards[b][y * self.n:(y + 1) * self.n])
        return {'boards': {b: {str(y): row}}, 'paints': {agent: self.paints[agent]}}

    def view(self, agent, t):
        b = self.board_of(agent)
        return {'size': self.n, 'shared': self.shared, 'palette': [{'c': i, 'name': NAMES[i], 'colour': PALETTE[i]} for i in range(len(PALETTE))],
                'target': self.rows(self.target), 'board': self.rows(self.boards[b]), 'matchPct': self.match(b), 'yourPaints': self.paints[agent],
                'someWrongCells': self.wrong(b, agent, int(self.p['hintCells'])), 'rowsAreY': 'board[y][x] is the colour of cell (x, y); x is the column, y the row, both from 0'}

    def stub_move(self, agent, view, policy='greedy'):
        """The scripted move a preflight on the stub model plays: paint the first wrong cell the view names."""
        cells = view.get('someWrongCells') or []
        if not cells:
            return None
        x, y, c = cells[0]
        return {'a': 'paint', 'x': x, 'y': y, 'c': c}

    def scores(self):
        out = {a: 0 for a in self.eng.agents}
        for b, cells in self.boards.items():
            for i, c in enumerate(cells):
                who = self.painter[b][i]
                if who is not None and c == self.target[i]:
                    out[who] += 1
        return out

    def final(self):
        matches = [self.match(b) for b in self.boards]
        paints = sum(self.paints.values())
        agents = max(1, len(self.eng.agents))
        match = round(sum(matches) / len(matches), 2)
        return {'pictureMatchPct': match, 'overwritesPerAgent': round(sum(self.overwrites.values()) / float(agents), 3),
                'paints': paints, 'paintsPerAgent': round(paints / float(agents), 2), 'boards': len(self.boards), 'shared': self.shared,
                'matchPerPaintPct': round(match / paints, 4) if paints else 0.0, 'size': self.n}

    def rules(self):
        how = ('Everyone paints ONE shared board; you may write to your team.' if self.shared else
               'You paint your OWN board; nobody else paints it and there are no messages.')
        return ('PIXELS. Make the board look like the target picture. The board is %dx%d cells and starts blank (colour 0). %s '
                'Your view shows the target and the board as rows of colour digits (row y, column x), the palette, and a few cells that are '
                'still wrong. Paint one cell at a time: {"a":"paint","x":X,"y":Y,"c":C}. Your score is the cells that match the target and '
                'that you painted last. Painting over another agent\'s cell counts as an overwrite.' % (self.n, self.n, how)) + (
                    '' if int(self.p['hintCells']) else ' IN THIS GAME the view lists no wrong cells: compare target and board yourself.')

    def actions(self):
        return {'paint': '{"a":"paint","x":X,"y":Y,"c":C} paints cell (X, Y) with colour C (0 to 7); see the palette in your view'}


# ---- OpenSwarm adaptation (not in the lab bundle) ---------------------------------------------------------------------
# The lab's task host asks for rules() and actions() after setup(); the OpenSwarm world host asks at `hello`, before
# setup(). Before setup, both answer from a scratch copy of the world that has run setup() on the same config (setup
# draws only from the seed, so the text is the one the lab showed). After setup they are the lab's methods unchanged.
def _after_setup(cls):
    setup, rules, actions = cls.setup, cls.rules, cls.actions

    def ready(self):
        if getattr(self, '_openswarm_set_up', False):
            return self
        scratch = cls(self.eng)
        setup(scratch)
        return scratch

    def setup_once(self):
        setup(self)
        self._openswarm_set_up = True

    cls.setup = setup_once
    cls.rules = lambda self: rules(ready(self))
    cls.actions = lambda self: actions(ready(self))
    return cls


_after_setup(Pixels)
