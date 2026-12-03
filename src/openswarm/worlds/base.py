"""What a task is to the arena engine.

A task is pure game logic: no clock, no files, no sockets. The engine hands it every accepted action and every due
timer with the game time in milliseconds; the task changes its state, emits events through the engine and says whom
to wake. Because time and order are inputs, feeding the same inputs to a fresh task gives the same events and scores.

To add a task: subclass Task, set `name`, implement the methods below, and register it in tasks/__init__.py.
tasks/template.py is a working example with tests (see implementation/lab/playbooks/add-a-task.md).
"""


class Task:
    name = 'task'
    unit = 'points'      # what one score unit is called
    scale = 1            # stored score units per displayed unit (scores are whole numbers; display = score / scale)
    defaults = {}        # task parameters and their defaults; an experiment may override any of them
    budget = {'actions': 30, 'perSecond': 0.5, 'burst': 3}   # default per-agent budget; an experiment may override

    def __init__(self, eng):
        self.eng = eng
        self.p = dict(self.defaults)
        self.p.update(eng.config.get('params') or {})

    # --- the engine calls these -------------------------------------------------------------------------------------
    def setup(self):
        """Build the initial state and the whole schedule from self.eng.rng(). Called once, before the game opens."""

    def on_open(self, t):
        """The game has opened at game time t (always 0). Schedule timers with self.eng.at(t, kind, payload)."""

    def act(self, t, agent, action, body):
        """One action from one agent, already inside its budget and rate. Returns (True, result dict) or
        (False, reason string). A refused action costs the agent nothing."""
        return False, 'this task takes no actions'

    def on_timer(self, t, kind, payload):
        """A timer scheduled with self.eng.at() is due."""

    def view(self, agent, t):
        """What this agent may see now: a small JSON object. Never another agent's private state."""
        return {}

    def scores(self):
        """{agent: whole number of score units} at this moment."""
        return {a: 0 for a in self.eng.agents}

    def settle(self, t):
        """Bring time-dependent scores up to game time t (called before scores are read). Default: nothing."""

    def close(self, t):
        """The game is closing at t: last settlement."""

    def final(self):
        """Task-specific figures for the scorer and the analyst (efficiency, counts), from state only."""
        return {}

    def rules(self):
        """The rules as the agent reads them: one paragraph."""
        return ''

    def actions(self):
        """{action name: one-line description with its fields}, shown to the agent."""
        return {}
