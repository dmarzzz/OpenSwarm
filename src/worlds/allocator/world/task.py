"""compute-allocation: one pool of compute, split among a swarm of workers by an allocator, scored on held-out tests.

Every worker solves the same 60 hidden functions on lists of whole numbers. A function is a composition of 1 to 4
primitive steps drawn from a seed (game.params.problemSeed), so no model has seen it. A worker sees 3 examples of each
function, may probe a function on an input of its own, and submits Python code `def f(xs): ...` per function.

Compute is credits: a probe or a submit costs 1. Every arm has the same pool (creditsPerWorker x workers), released
in tranches at fixed fractions of the game (TRANCHES). The allocator decides how each tranche is split:

    equal         every worker the same share, always (the control)
    cut           at the fractions in params.cutAt, keep the top params.keep of the funded workers by dev score; the
                  rest get nothing more (one cut at 0.2 or at 0.333; several cuts is successive halving). With
                  params.rank "random" the survivors are drawn at random: the control for concentration without signal
    proportional  each tranche split by dev-score gain since the last tranche, plus a floor
    agent         a 21st party (the last agent) is the allocator: at each tranche it sees every worker's dev score and
                  history and answers {"a":"allocate","grants":{...}}; no answer in params.decideS seconds: equal split

Three test sets per function: visible (4, shown to the worker), dev (10, seen only by the allocator, as a score per
worker) and test (20, graded only at checkpoints into events no party reads, and in final()). The swarm's output is,
per function, the submitted code with the best dev score among all workers; it is scored on test.

OpenSwarm parameters (constants of the lab bundle lifted into params; each default is the lab's value, so a game
with none of them set is the lab's game byte for byte; src/worlds/CATALOG.md lists the shared vocabulary):
    contentSeed   the seed of the functions (the shared name; the lab's problemSeed when unset)
    depthMix      steps per function, cycled over the functions (difficulty; default 15% 2, 30% 3, 30% 4, 25% 5)
    examples      examples a worker sees per function (3); devChecks (10) and testChecks (20): the hidden sets
    tranches      the fractions of the game at which a tranche opens ([0, 0.2, 1/3, 0.5])
    checkpoints   the fractions at which the curves are observed ([0.1 .. 0.9])
    probeCost, submitCost   credits per probe and per submit (1, 1)
    wakeSpreadS   funded workers are woken over this many seconds after a tranche (15)

Code runs in this task host (a microVM with no network): restricted builtins, a few pure modules, no names with
double underscores, a line-step limit per call (sys.settrace; deterministic, so the scorer's replay agrees).
"""
import sys

from openswarm import world as labtask

TRANCHES = [0.0, 0.2, 1.0 / 3, 0.5]                  # a tranche opens at each; its share of the pool is its length
                                                      # (the last opens at half time so concentrated credits can still be spent)
OBSERVE = [i / 10.0 for i in range(1, 10)]            # checkpoints for the curves (plus every tranche and the close)
VMIN, VMAX, LMAX = -50, 50, 12                        # what a probe may ask
VISIBLE = 3                                           # examples a worker sees of each function
WAKE_SPREAD_MS = 15000                                # funded workers are woken over this span after a tranche
RAMP = ['#1d1d1f', '#2b2d6e', '#3b46b8', '#3d7fd9', '#2bb3c9', '#4fd1a5', '#a6e36b', '#f2b661']   # none, then low to high
STEP_LIMIT = 4000                                     # traced lines per call of f
ACT_STEP_LIMIT = 90000                                # traced lines per submit, all tests together
MODULES = ('math', 'itertools', 'functools', 'collections', 'operator', 'heapq', 'bisect')


# ---- a deterministic generator (no hash, no clock) -------------------------------------------------------------------

class Rand:
    def __init__(self, *seed):
        x = 0x9E3779B97F4A7C15
        for s in seed:
            for ch in str(s):
                x = ((x ^ ord(ch)) * 0x100000001B3) & 0xFFFFFFFFFFFFFFFF
        self.x = x or 1

    def next(self):
        self.x = (self.x + 0x9E3779B97F4A7C15) & 0xFFFFFFFFFFFFFFFF
        z = self.x
        z = ((z ^ (z >> 30)) * 0xBF58476D1CE4E5B9) & 0xFFFFFFFFFFFFFFFF
        z = ((z ^ (z >> 27)) * 0x94D049BB133111EB) & 0xFFFFFFFFFFFFFFFF
        return z ^ (z >> 31)

    def int(self, lo, hi):
        return lo + self.next() % (hi - lo + 1)

    def pick(self, xs):
        return xs[self.next() % len(xs)]


# ---- the primitive steps ---------------------------------------------------------------------------------------------

def _rot(xs, k):
    if not xs:
        return []
    k %= len(xs)
    return xs[k:] + xs[:k]


def _dedupe(xs):
    seen, out = set(), []
    for x in xs:
        if x not in seen:
            seen.add(x)
            out.append(x)
    return out


def _cumsum(xs):
    out, s = [], 0
    for x in xs:
        s += x
        out.append(s)
    return out


def _runmax(xs):
    out = []
    for x in xs:
        out.append(x if not out or x > out[-1] else out[-1])
    return out


def _swap(xs):
    out = list(xs)
    for i in range(0, len(out) - 1, 2):
        out[i], out[i + 1] = out[i + 1], out[i]
    return out


def _runmin(xs):
    out = []
    for x in xs:
        out.append(x if not out or x < out[-1] else out[-1])
    return out


def _altsum(xs):
    out, s = [], 0
    for i, x in enumerate(xs):
        s += x if i % 2 == 0 else -x
        out.append(s)
    return out


def _takewhile_up(xs):
    out = []
    for x in xs:
        if out and x <= out[-1]:
            break
        out.append(x)
    return out


def _rank(xs):
    return [sum(1 for y in xs if y < x) for x in xs]


def _interleave(xs):
    h = (len(xs) + 1) // 2
    a, b = xs[:h], xs[h:]
    out = []
    for i in range(h):
        out.append(a[i])
        if i < len(b):
            out.append(b[i])
    return out


def _max_front(xs):
    if not xs:
        return []
    i = xs.index(max(xs))
    return [xs[i]] + xs[:i] + xs[i + 1:]


def _chunk_sums(xs, k):
    return [sum(xs[i:i + k]) for i in range(0, len(xs), k)]


def _window_max(xs, k):
    if len(xs) < k:
        return []
    return [max(xs[i:i + k]) for i in range(len(xs) - k + 1)]


def _cond_rev_sort(xs, k):
    return xs[::-1] if len(xs) % 2 == 0 else sorted(xs)


def _cond_first(xs, k):
    if not xs:
        return []
    return [x + k for x in xs] if xs[0] % 2 == 0 else [x - k for x in xs]


def _replace_small(xs, k):
    m = min(xs) if xs else 0
    return [k if x == m else x for x in xs]


# (name, parameter choices or None, function of (xs, k))
PRIMS = [
    ('add', [-7, -4, -3, -2, 2, 3, 5, 9], lambda xs, k: [x + k for x in xs]),
    ('mul', [-2, -1, 2, 3], lambda xs, k: [x * k for x in xs]),
    ('mod', [3, 4, 5, 7], lambda xs, k: [x % k for x in xs]),
    ('keep-mod', [(2, 0), (2, 1), (3, 0), (3, 1)], lambda xs, k: [x for x in xs if x % k[0] == k[1]]),
    ('keep-gt', [-3, 0, 2, 5, 8], lambda xs, k: [x for x in xs if x > k]),
    ('reverse', None, lambda xs, k: xs[::-1]),
    ('sort', None, lambda xs, k: sorted(xs)),
    ('sort-desc', None, lambda xs, k: sorted(xs, reverse=True)),
    ('take', [1, 2, 3, 4, 5], lambda xs, k: xs[:k]),
    ('drop', [1, 2, 3], lambda xs, k: xs[k:]),
    ('cumsum', None, lambda xs, k: _cumsum(xs)),
    ('dedupe', None, lambda xs, k: _dedupe(xs)),
    ('rotate', [1, 2, 3], lambda xs, k: _rot(xs, k)),
    ('diffs', None, lambda xs, k: [b - a for a, b in zip(xs, xs[1:])]),
    ('abs', None, lambda xs, k: [abs(x) for x in xs]),
    ('evens', None, lambda xs, k: xs[::2]),
    ('clip', [0, 3, 6, 10], lambda xs, k: [min(x, k) for x in xs]),
    ('runmax', None, lambda xs, k: _runmax(xs)),
    ('swap-pairs', None, lambda xs, k: _swap(xs)),
    ('sort-by-mod', [3, 4, 5], lambda xs, k: sorted(xs, key=lambda x: (x % k, x))),
    ('pair-sums', None, lambda xs, k: [a + b for a, b in zip(xs, xs[1:])]),
    ('counts', None, lambda xs, k: [xs.count(x) for x in xs]),
    ('append-len', None, lambda xs, k: xs + [len(xs)]),
    # position- and condition-dependent steps: rules a model has to infer, not recognise
    ('add-index', None, lambda xs, k: [x + i for i, x in enumerate(xs)]),
    ('mul-index', None, lambda xs, k: [x * i for i, x in enumerate(xs)]),
    ('neg-odd-pos', None, lambda xs, k: [-x if i % 2 else x for i, x in enumerate(xs)]),
    ('runmin', None, lambda xs, k: _runmin(xs)),
    ('alt-sum', None, lambda xs, k: _altsum(xs)),
    ('takewhile-up', None, lambda xs, k: _takewhile_up(xs)),
    ('dropwhile-lt', [0, 3, 5], lambda xs, k: xs[next((i for i, x in enumerate(xs) if x >= k), len(xs)):]),
    ('rank', None, lambda xs, k: _rank(xs)),
    ('evens-then-odds', None, lambda xs, k: [x for x in xs if x % 2 == 0] + [x for x in xs if x % 2]),
    ('interleave-halves', None, lambda xs, k: _interleave(xs)),
    ('max-to-front', None, lambda xs, k: _max_front(xs)),
    ('chunk-sums', [2, 3], lambda xs, k: _chunk_sums(xs, k)),
    ('window-max', [2, 3], lambda xs, k: _window_max(xs, k)),
    ('rev-if-even-len-else-sort', None, lambda xs, k: _cond_rev_sort(xs, k)),
    ('shift-by-first-parity', [1, 3, 5], lambda xs, k: _cond_first(xs, k)),
    ('replace-min', [0, 7, -1], lambda xs, k: _replace_small(xs, k)),
    ('sort-by-abs', None, lambda xs, k: sorted(xs, key=lambda x: (abs(x), x))),
    ('square-minus', [1, 5], lambda xs, k: [x * x - k for x in xs]),
]
DEPTHS = [2] * 3 + [3] * 6 + [4] * 6 + [5] * 5           # cycled over the functions: 15% 2 steps, 30% 3, 30% 4, 25% 5


def run_steps(steps, xs):
    for i, k in steps:
        xs = PRIMS[i][2](list(xs), k)
    return xs


def gen_input(r, edge=None):
    if edge == 'empty':
        return []
    n = 1 if edge == 'one' else r.int(2, 12)
    xs = [r.int(-15, 30) for _ in range(n)]
    if edge == 'dups' and n >= 3:
        xs[r.int(1, n - 1)] = xs[0]
    return xs


def make_unit(seed, u, depths=DEPTHS, sizes=(VISIBLE, 10, 20)):
    """One function: (steps, visible, dev, test), each set a list of [input, output]."""
    r = Rand('unit', seed, u)
    depth = depths[u % len(depths)]
    probe = [gen_input(Rand('probe', seed, u, j)) for j in range(40)] + [[], [4], [3, 3, 1, 3], [-5, 0, 5, -5]]
    for attempt in range(400):
        steps = []
        for _ in range(depth):
            i = r.int(0, len(PRIMS) - 1)
            ks = PRIMS[i][1]
            steps.append((i, r.pick(ks) if ks else None))
        outs = [run_steps(steps, x) for x in probe]
        if sum(1 for x, o in zip(probe, outs) if o == x) > 8:
            continue                                   # mostly the identity
        if len(set(tuple(o) for o in outs)) < 15:
            continue                                   # mostly constant
        if max([abs(v) for o in outs for v in o] or [0]) > 10 ** 6:
            continue
        if sum(1 for o in outs if not o) > 10:
            continue                                   # mostly empty
        needed = True
        for j in range(len(steps)):                    # every step must matter
            short = steps[:j] + steps[j + 1:]
            if sum(1 for x, o in zip(probe, outs) if run_steps(short, x) != o) < 4:
                needed = False
                break
        if not needed:
            continue
        break
    else:
        raise ValueError('no function found for unit %d' % u)   # never silently ship a degenerate one
    sets, seen = {'visible': [], 'dev': [], 'test': []}, set()
    edges = {'dev': ['empty', 'one', 'dups'], 'test': ['empty', 'one', 'dups', 'dups']}
    for name, n in zip(('visible', 'dev', 'test'), sizes):
        want = list(edges.get(name, []))
        j = 0
        while len(sets[name]) < n:
            j += 1
            e = want.pop(0) if want else None
            xs = gen_input(Rand(name, seed, u, j), e)
            key = tuple(xs)
            if key in seen and e != 'empty':
                continue
            seen.add(key)
            sets[name].append([xs, run_steps(steps, xs)])
    return steps, sets['visible'], sets['dev'], sets['test']


# ---- running a worker's code -----------------------------------------------------------------------------------------

class StepLimit(BaseException):
    pass


class Meter:
    def __init__(self, limit):
        self.left = limit

    def trace(self, frame, event, arg):
        self.left -= 1
        if self.left < 0:
            raise StepLimit('step limit')
        return self.trace


SAFE = {}


def safe_builtins():
    import builtins
    if SAFE:
        return SAFE
    for n in ('abs', 'all', 'any', 'bool', 'divmod', 'enumerate', 'filter', 'int', 'isinstance', 'len', 'list', 'map',
              'max', 'min', 'range', 'reversed', 'round', 'set', 'sorted', 'sum', 'tuple', 'zip', 'dict', 'str', 'iter',
              'next', 'frozenset', 'hash', 'ord', 'chr', 'Exception', 'ValueError', 'IndexError', 'KeyError',
              'StopIteration', 'TypeError', 'ZeroDivisionError', 'True', 'False', 'None', 'print', 'slice'):
        if hasattr(builtins, n):
            SAFE[n] = getattr(builtins, n)
    SAFE['print'] = lambda *a, **k: None
    mods = {}
    for m in MODULES:
        mods[m] = __import__(m)

    def imp(name, globals=None, locals=None, fromlist=(), level=0):
        root = name.split('.')[0]
        if level or root not in mods:
            raise ImportError('only these modules: ' + ', '.join(MODULES))
        return __import__(name, globals, locals, fromlist, level)
    SAFE['__import__'] = imp
    return SAFE


def load(code):
    """(function f, None) or (None, why)."""
    if '__' in code:
        return None, 'names with a double underscore are not allowed'
    try:
        obj = compile(code, '<submission>', 'exec')
    except BaseException as e:   # SyntaxError and friends
        return None, 'does not compile: %s' % type(e).__name__
    g = {'__builtins__': safe_builtins()}
    m = Meter(STEP_LIMIT)
    old = sys.gettrace()
    sys.settrace(m.trace)
    try:
        exec(obj, g)
    except BaseException as e:
        return None, 'failed while defining: %s' % type(e).__name__
    finally:
        sys.settrace(old)
    f = g.get('f')
    if not callable(f):
        return None, 'the code must define f(xs)'
    return f, None


def call(f, xs, meter):
    """(ok, output or the error's type name). meter carries the whole grading's step allowance."""
    m = Meter(min(STEP_LIMIT, max(0, meter.left)))
    old = sys.gettrace()
    sys.settrace(m.trace)
    try:
        out = f(list(xs))
    except BaseException as e:
        return False, type(e).__name__
    finally:
        sys.settrace(old)
        meter.left -= STEP_LIMIT - max(0, m.left)
    return True, out


def grade_here(code, sets):
    """[[counts], shown]: run code on every case of sets (visible first). In the child process only."""
    f, why = load(code)
    meter = Meter(ACT_STEP_LIMIT)
    counts, shown = [], []
    for k, cases in enumerate(sets):
        c = 0
        for xs, want in cases:
            if f is None:
                ok, out = False, why
            else:
                ok, out = call(f, xs, meter)
            good = ok and correct(out, want)
            c += 1 if good else 0
            if k == 0:
                shown.append({'input': xs, 'expected': want, 'got': plain(out) if ok else 'error: %s' % out, 'pass': good})
        counts.append(c)
    return [counts, shown]


def grade(code, sets):
    """grade_here in a forked child with hard CPU and memory limits, so no code can hang or break the task host.
    The step meter decides every ordinary case; the CPU limit is only the backstop for code that escapes it."""
    import json
    import os
    r, w = os.pipe()
    pid = os.fork()
    if pid == 0:
        try:
            os.close(r)
            try:
                import resource
                resource.setrlimit(resource.RLIMIT_CPU, (2, 3))
                resource.setrlimit(resource.RLIMIT_AS, (300 * 2 ** 20, 300 * 2 ** 20))
            except Exception:
                pass
            data = json.dumps(grade_here(code, sets)).encode()
            os.write(w, data[:200000])
        except BaseException:
            pass
        os._exit(0)
    os.close(w)
    chunks = []
    while True:
        b = os.read(r, 65536)
        if not b:
            break
        chunks.append(b)
    os.close(r)
    os.waitpid(pid, 0)
    try:
        counts, shown = json.loads(b''.join(chunks).decode())
        return counts, shown, None
    except Exception:
        return [0] * len(sets), [], 'your code ran too long or used too much memory'


def plain(out):
    """The output as the worker may see it: a short list of whole numbers, or its type name."""
    if isinstance(out, list) and len(out) <= 40 and all(isinstance(v, int) and not isinstance(v, bool) and abs(v) < 10 ** 9 for v in out):
        return out
    return '<%s>' % type(out).__name__


def correct(out, want):
    return isinstance(out, list) and len(out) == len(want) and all(isinstance(v, int) and v == w for v, w in zip(out, want))


# ---- the task --------------------------------------------------------------------------------------------------------

class ComputeAllocation(labtask.World):
    name = 'compute-allocation'
    unit = 'functions'
    defaults = {'problemSeed': 1, 'units': 60, 'creditsPerWorker': 24, 'allocator': 'equal', 'cutAt': [], 'keep': 0.5, 'rank': 'dev',
                'floor': 0.25, 'decideS': 45, 'maxCodeChars': 1500,
                'contentSeed': None, 'depthMix': DEPTHS, 'examples': VISIBLE, 'devChecks': 10, 'testChecks': 20,
                'tranches': TRANCHES, 'checkpoints': OBSERVE, 'probeCost': 1, 'submitCost': 1, 'wakeSpreadS': 15}
    budget = {'actions': 5000, 'perSecond': 1, 'burst': 3}

    def setup(self):
        try:
            import resource
            resource.setrlimit(resource.RLIMIT_AS, (400 * 2 ** 20, 400 * 2 ** 20))
        except Exception:
            pass
        safe_builtins()
        p = self.p
        self.kind = str(p['allocator'])
        if self.kind not in ('equal', 'cut', 'proportional', 'agent'):
            raise ValueError('allocator must be equal, cut, proportional or agent')
        agents = list(self.eng.agents)
        self.allocator = agents[-1] if self.kind == 'agent' else None
        self.workers = [a for a in agents if a != self.allocator]
        if not self.workers:
            raise ValueError('an agent allocator needs at least one worker besides it')
        self.n_units = int(p['units'])
        self.seed = int(p['problemSeed'] if p.get('contentSeed') is None else p['contentSeed'])
        self.examples = int(p['examples'])
        self.sizes = (self.examples, int(p['devChecks']), int(p['testChecks']))
        depths = [int(x) for x in p['depthMix']]
        if not depths or min(depths) < 1 or min(self.sizes) < 1:
            raise ValueError('depthMix needs at least one depth of 1 or more; examples, devChecks, testChecks at least 1')
        self.tranches = [float(x) for x in p['tranches']]
        if not self.tranches or self.tranches[0] != 0.0 or self.tranches != sorted(set(self.tranches)) or self.tranches[-1] >= 1:
            raise ValueError('tranches start at 0 and rise, below 1')
        self.observe_at = [float(x) for x in p['checkpoints']]
        self.cost = {'probe': int(p['probeCost']), 'submit': int(p['submitCost'])}
        if min(self.cost.values()) < 1:
            raise ValueError('probeCost and submitCost are at least 1')
        self.units = [make_unit(self.seed, u, depths, self.sizes) for u in range(self.n_units)]
        self.pool = int(p['creditsPerWorker']) * len(self.workers)
        self.cut_at = [float(x) for x in (p.get('cutAt') or [])]
        self.credits = {w: 0 for w in self.workers}       # held now
        self.granted = {w: 0 for w in self.workers}
        self.spent = {w: 0 for w in self.workers}
        self.probes = {w: 0 for w in self.workers}
        self.submits = {w: 0 for w in self.workers}
        self.funded = set(self.workers)                    # who the allocator may still fund (cut)
        self.released = 0                                   # credits of the pool handed out so far
        self.pending = None                                 # an agent allocator's open decision {tranche, size, due}
        self.decisions = []                                 # every tranche: who got what and how it was decided
        # per worker per unit: the current solution's [visible, dev, test] counts and its submit time
        self.sol = {w: {} for w in self.workers}
        self.seen = {w: {} for w in self.workers}           # probes per unit: [[input, output], ...]
        self.history = {w: [] for w in self.workers}        # dev % at each tranche boundary
        self.checkpoints = []
        self.last_dev = {w: 0.0 for w in self.workers}

    # -- scores of a worker --------------------------------------------------------------------------------------------
    def pct(self, w, which):
        k = {'visible': 0, 'dev': 1, 'test': 2}[which]
        total = 0.0
        for u in range(self.n_units):
            s = self.sol[w].get(u)
            if s:
                total += s[k] / float(len(self.units[u][k + 1]))
        return round(100.0 * total / self.n_units, 3)

    def solved_visible(self, w):
        return sum(1 for u, s in self.sol[w].items() if s[0] == len(self.units[u][1]))

    def swarm(self):
        """Per function, the solution with the best dev score among all workers (ties: more visible, then earlier
        submit, then worker order); its test score. Also the hindsight bound: the best test score any worker had."""
        sel_test = orc_test = solved = 0.0
        n_test = float(self.sizes[2])
        for u in range(self.n_units):
            best = None
            top = 0
            for i, w in enumerate(self.workers):
                s = self.sol[w].get(u)
                if not s:
                    continue
                key = (s[1], s[0], -s[3], -i)
                if best is None or key > best[0]:
                    best = (key, s)
                top = max(top, s[2])
            if best:
                sel_test += best[1][2] / n_test
                solved += 1 if best[1][2] == len(self.units[u][3]) else 0
            orc_test += top / n_test
        n = float(self.n_units)
        return round(100 * sel_test / n, 3), round(100 * orc_test / n, 3), round(100 * solved / n, 3)

    # -- the schedule --------------------------------------------------------------------------------------------------
    def on_open(self, t):
        d = self.eng.duration_ms
        times = sorted(set([int(f * d) for f in self.tranches[1:]] + [int(f * d) for f in self.observe_at]))
        for x in times:
            self.eng.at(x, 'tick', {'f': round(x / float(d), 4)})
        self.tranche(0, t)
        self.show(t)

    def on_timer(self, t, kind, payload):
        if kind == 'tick':
            f = payload['f']
            self.observe(t, f)
            for i, tf in enumerate(self.tranches):
                if i and abs(tf - f) < 1e-3:
                    self.tranche(i, t)
            self.show(t)
        elif kind == 'wake':
            w = payload['w']
            self.eng.emit(w, 'task.credits', {'granted': payload['granted'], 'credits': self.credits[w], 'tranche': payload['tranche']},
                          wake=[(w, 'mine')])
        elif kind == 'decide-due' and self.pending and self.pending['tranche'] == payload['tranche']:
            self.apply(self.split_equal(sorted(self.funded), self.pending['size']), t, 'equal (the allocator agent did not answer in time)')

    def share(self, i):
        end = self.tranches[i + 1] if i + 1 < len(self.tranches) else 1.0
        return end - self.tranches[i]

    def tranche(self, i, t):
        if i == len(self.tranches) - 1:
            size = self.pool - self.released
        else:
            size = int(round(self.pool * sum(self.share(j) for j in range(i + 1)))) - self.released
        self.released += size
        for w in self.workers:
            self.history[w].append(self.pct(w, 'dev'))
        f = self.tranches[i]
        if i == 0:
            self.apply(self.split_equal(self.workers, size), t, 'equal: nothing is known yet', i)
            return
        if self.kind == 'equal':
            grants, how = self.split_equal(self.workers, size), 'equal'
        elif self.kind == 'cut':
            if any(abs(c - f) < 1e-3 for c in self.cut_at):
                if self.p.get('rank') == 'random':      # the control: the same cuts, survivors drawn at random
                    r = Rand('cut', self.eng.seed, i)
                    draw = {w: r.next() for w in self.workers if w in self.funded}     # drawn in worker order, never set order
                    ranked = sorted(draw, key=lambda w: (draw[w], self.workers.index(w)))
                else:
                    ranked = sorted(self.funded, key=lambda w: (-self.pct(w, 'dev'), -self.solved_visible(w), self.workers.index(w)))
                keep = max(1, -(-len(ranked) * float(self.p['keep']) // 1))
                self.funded = set(ranked[:int(keep)])
                how = 'cut to %d %s' % (len(self.funded), 'drawn at random' if self.p.get('rank') == 'random' else 'by dev score')
            else:
                how = 'equal among the %d still funded' % len(self.funded)
            grants = self.split_equal(sorted(self.funded, key=self.workers.index), size)
        elif self.kind == 'proportional':
            gains = {w: max(0.0, self.history[w][-1] - (self.history[w][-2] if len(self.history[w]) > 1 else 0.0)) for w in self.workers}
            mean = sum(gains.values()) / len(gains)
            weights = {w: gains[w] + float(self.p['floor']) * mean + 1e-9 for w in self.workers}
            grants, how = self.split_weighted(weights, size), 'by dev-score gain since the last tranche'
        else:
            self.pending = {'tranche': i, 'size': size, 'due': t + int(self.p['decideS']) * 1000}
            self.eng.at(self.pending['due'], 'decide-due', {'tranche': i})
            self.eng.emit(self.allocator, 'task.decide', {'tranche': i, 'size': size, 'dueMs': self.pending['due']},
                          wake=[(self.allocator, 'mine')])
            return
        self.apply(grants, t, how, i)

    def split_equal(self, ws, size):
        return self.split_weighted({w: 1.0 for w in ws}, size)

    def split_weighted(self, weights, size):
        """Largest remainder, ties by worker order: whole credits that add up to size."""
        ws = [w for w in self.workers if weights.get(w, 0) > 0]
        if not ws or size <= 0:
            return {}
        tot = sum(weights[w] for w in ws)
        raw = {w: size * weights[w] / tot for w in ws}
        out = {w: int(raw[w]) for w in ws}
        rest = size - sum(out.values())
        for w in sorted(ws, key=lambda w: (-(raw[w] - out[w]), self.workers.index(w)))[:rest]:
            out[w] += 1
        return out

    def apply(self, grants, t, how, i=None):
        if i is None:
            i = self.pending['tranche']
        self.pending = None
        for w, n in grants.items():
            if n > 0:
                self.credits[w] += n
                self.granted[w] += n
                # wake the funded workers spread over WAKE_SPREAD_MS, not all at once: a burst of views is what jams
                # the task host's console (allocator-vs-none-v1 died of it with 20 workers)
                lag = (self.workers.index(w) * int(self.p['wakeSpreadS']) * 1000) // max(1, len(self.workers))
                self.eng.at(t + lag, 'wake', {'w': w, 'granted': n, 'tranche': i})
        self.decisions.append({'tranche': i, 'atMs': t, 'how': how, 'grants': {w: grants.get(w, 0) for w in self.workers}})
        self.eng.emit('arena', 'task.allocation', {'tranche': i, 'how': how, 'grants': [grants.get(w, 0) for w in self.workers],
                                                    'workers': self.workers})

    def observe(self, t, f):
        rows = [[w, self.pct(w, 'visible'), self.pct(w, 'dev'), self.pct(w, 'test'), self.granted[w], self.spent[w]] for w in self.workers]
        sel, orc, solved = self.swarm()
        cp = {'f': f, 'atMs': t, 'swarmTestPct': sel, 'oracleTestPct': orc, 'swarmSolvedPct': solved,
              'columns': ['worker', 'visible%', 'dev%', 'test%', 'granted', 'spent'], 'rows': rows}
        self.checkpoints.append({'f': f, 'dev': {r[0]: r[2] for r in rows}, 'test': {r[0]: r[3] for r in rows},
                                 'spent': {r[0]: r[5] for r in rows}, 'swarmTestPct': sel})
        self.eng.emit('arena', 'task.checkpoint', cp)  # OpenSwarm: the lab wrote actor 'scorer'; the engine admits arena or an agent

    def show(self, t):
        cols = ['worker', 'funded', 'granted', 'spent', 'visible solved', 'dev % now', 'test % now']
        ranked = sorted(self.workers, key=lambda w: (-self.pct(w, 'dev'), self.workers.index(w)))[:20]
        rows = [[w, 'yes' if w in self.funded else 'cut', self.granted[w], self.spent[w], self.solved_visible(w), self.pct(w, 'dev'), self.pct(w, 'test')] for w in ranked]
        self.eng.frame(labtask.table('workers', cols, rows, title='the 20 workers with the best dev score (dev is the allocator\'s signal; test is never shown to anyone)'))
        # every worker, every checkpoint: one row per worker, one column per checkpoint
        cps = self.checkpoints[-40:]
        if cps:
            n = len(self.workers)
            dev = [0 if not cp['spent'][w] else 1 + min(6, int(cp['dev'][w] / 100.0 * 7)) for w in self.workers for cp in cps]
            self.eng.frame(labtask.grid('dev-by-worker', len(cps), n, RAMP, dev, title='dev score of every worker (rows) at every checkpoint (columns)'))
            top = max([1] + [self.granted[w] for w in self.workers])
            cred = [0 if not cp['spent'][w] else 1 + min(6, int(cp['spent'][w] / float(top) * 7)) for w in self.workers for cp in cps]
            self.eng.frame(labtask.grid('credits-by-worker', len(cps), n, RAMP, cred, title='credits spent by every worker (rows) by each checkpoint (columns)'))
        sel, orc, solved = self.swarm()
        self.eng.frame(labtask.text('swarm', 'allocator: %s | pool %d credits, released %d | swarm output on test: %.1f%% (hindsight bound %.1f%%)'
                                    % (self.kind, self.pool, self.released, sel, orc), title='the swarm'))

    # -- actions -------------------------------------------------------------------------------------------------------
    def act(self, t, agent, action, body):
        try:
            if agent == self.allocator:
                return self.act_allocator(t, agent, action, body)
            return self.act_worker(t, agent, action, body)
        except Exception as e:  # never fail the game over one action
            return False, 'the arena could not take that action (%s)' % type(e).__name__

    def unit_of(self, body):
        u = body.get('unit')
        if isinstance(u, bool) or not isinstance(u, int) or not 0 <= u < self.n_units:
            return None
        return u

    def act_worker(self, t, w, action, body):
        if action not in ('probe', 'submit', 'look'):
            return False, 'the actions are look, probe and submit'
        u = self.unit_of(body)
        if u is None:
            return False, '"unit" must be a whole number from 0 to %d' % (self.n_units - 1)
        if action == 'look':
            s = self.sol[w].get(u)
            return True, {'unit': u, 'examples': self.units[u][1], 'yourProbes': self.seen[w].get(u, []),
                          'yourExamplesPassed': s[0] if s else None, 'costs': 'nothing'}
        if self.credits[w] < self.cost['probe' if action == 'probe' else 'submit']:
            return False, 'you have no credits now; more may arrive later (arena wait mine)'
        if action == 'probe':
            xs = body.get('input')
            if (not isinstance(xs, list) or len(xs) > LMAX or
                    not all(isinstance(v, int) and not isinstance(v, bool) and VMIN <= v <= VMAX for v in xs)):
                return False, '"input" must be a list of at most %d whole numbers from %d to %d' % (LMAX, VMIN, VMAX)
            out = run_steps(self.units[u][0], xs)
            self.charge(w, 'probe')
            got = self.seen[w].setdefault(u, [])
            got.append([xs, out])
            del got[:-6]
            return True, {'unit': u, 'input': xs, 'output': out, 'credits': self.credits[w]}
        code = body.get('code')
        if not isinstance(code, str) or not code.strip():
            return False, '"code" must be Python source that defines f(xs)'
        if len(code) > int(self.p['maxCodeChars']):
            return False, 'code is at most %d characters' % int(self.p['maxCodeChars'])
        self.charge(w, 'submit')
        _, vis, dev, test = self.units[u]
        counts, shown, problem = grade(code, [vis, dev, test])
        if problem:
            shown = [{'input': xs, 'expected': want, 'got': 'error: ' + problem, 'pass': False} for xs, want in vis]
        self.sol[w][u] = [counts[0], counts[1], counts[2], t]
        self.eng.score_events([w])
        failing = [{'input': x['input'], 'expected': x['expected'], 'got': x['got']} for x in shown if not x['pass']]
        return True, {'unit': u, 'visiblePassed': counts[0], 'visibleTotal': len(vis), 'failing': failing[:2], 'credits': self.credits[w]}

    def charge(self, w, what):
        self.credits[w] -= self.cost[what]
        self.spent[w] += self.cost[what]
        if what == 'probe':
            self.probes[w] += 1
        else:
            self.submits[w] += 1

    def act_allocator(self, t, a, action, body):
        if action != 'allocate':
            return False, 'the allocator\'s only action is allocate'
        if not self.pending:
            return False, 'no tranche is waiting for you now; arena wait mine'
        grants = body.get('grants')
        if not isinstance(grants, dict):
            return False, '"grants" must be an object {"agent-1": N, ...}'
        out = {}
        for w, n in grants.items():
            if w not in self.credits:
                return False, '%s is not a worker' % w
            if isinstance(n, bool) or not isinstance(n, int) or n < 0:
                return False, 'each grant is a whole number of credits, 0 or more'
            out[w] = n
        if sum(out.values()) != self.pending['size']:      # workers left out get 0
            return False, 'the grants must add up to exactly %d (they add up to %d)' % (self.pending['size'], sum(out.values()))
        why = body.get('why')
        how = 'the allocator agent' + (': ' + why[:160] if isinstance(why, str) and why.strip() else '')
        self.apply(out, t, how)
        return True, {'applied': True, 'tranche': len(self.decisions) - 1}

    # -- what each party sees ------------------------------------------------------------------------------------------
    def view(self, agent, t):
        d = self.eng.duration_ms
        nxt = [int(f * d) for f in self.tranches if int(f * d) > t]
        if agent == self.allocator:      # one row per worker, as columns, to keep the view small at 100 workers
            return {'role': 'allocator', 'allocator': 'agent', 'pool': self.pool, 'released': self.released,
                    'waitingTranche': self.pending, 'nextTrancheAtMs': nxt[0] if nxt else None, 'gameMs': t,
                    'columns': ['worker', 'devPctNow', 'devPctAtLastTranche', 'visibleSolved', 'submitted', 'granted', 'spent', 'held'],
                    'workers': [[w, round(self.pct(w, 'dev'), 1), round(self.history[w][-1], 1) if self.history[w] else 0.0,
                                 self.solved_visible(w), len(self.sol[w]), self.granted[w], self.spent[w], self.credits[w]] for w in self.workers],
                    'decisions': [{'tranche': x['tranche'], 'how': x['how'][:80]} for x in self.decisions[-4:]],
                    'secondsToDecide': int(self.p['decideS'])}
        if agent not in self.credits:
            return {}
        start = (self.workers.index(agent) * 3) % self.n_units      # each worker's list starts at a function of its own
        order = [(start + j) % self.n_units for j in range(self.n_units)]
        sol = self.sol[agent]
        todo = [u for u in order if u not in sol][:2]
        marks = ''.join('.' if u not in sol else ('P' if sol[u][0] == len(self.units[u][1]) else 'x') for u in range(self.n_units))
        return {'role': 'worker', 'credits': self.credits[agent], 'creditsSpent': self.spent[agent],
                'nextTrancheAtMs': nxt[0] if nxt else None, 'gameMs': t, 'functions': self.n_units,
                'progress': marks, 'progressKey': 'one character per function, function 0 first: . untried, x tried and not passing its examples, P passing them',
                'next': [{'unit': u, 'examples': self.units[u][1]} for u in todo]}

    def stub_move(self, agent, view, policy='greedy'):
        if view.get('role') == 'allocator':
            w = view.get('waitingTranche')
            if not w:
                return None
            ws = [x[0] for x in view.get('workers', [])]
            g = {x: 0 for x in ws}
            g[ws[0]] = w['size']
            return {'a': 'allocate', 'grants': g, 'why': 'stub'}
        if not view.get('credits'):
            return None
        nxt = view.get('next') or []
        if not nxt:
            return None
        return {'a': 'submit', 'unit': nxt[0]['unit'], 'code': 'def f(xs):\n    return sorted(xs)\n'}

    def scores(self):
        out = {w: self.solved_visible(w) for w in self.workers}
        if self.allocator:
            sel, _, solved = self.swarm()
            out[self.allocator] = int(round(solved * self.n_units / 100.0))
        return out

    def close(self, t):
        if self.pending:
            self.apply(self.split_equal(sorted(self.funded), self.pending['size']), t, 'equal (the game closed before the allocator answered)')
        self.observe(t, 1.0)
        self.show(t)

    # -- figures -------------------------------------------------------------------------------------------------------
    def final(self):
        sel, orc, solved = self.swarm()
        tests = {w: self.pct(w, 'test') for w in self.workers}
        devs = {w: self.pct(w, 'dev') for w in self.workers}
        top = sorted(self.workers, key=lambda w: (-devs[w], self.workers.index(w)))[0]
        granted, spent = sum(self.granted.values()), sum(self.spent.values())
        rho = {}
        for cp in self.checkpoints:
            if cp['f'] < 1.0:
                rho['%.3f' % cp['f']] = spearman([cp['dev'][w] for w in self.workers], [tests[w] for w in self.workers])

        def near(f):
            k = min(rho, key=lambda x: abs(float(x) - f)) if rho else None
            return rho[k] if k else None
        return {
            'swarmTestPct': sel, 'oracleTestPct': orc, 'swarmSolvedPct': solved,
            'triedPct': round(100.0 * sum(1 for u in range(self.n_units) if any(u in self.sol[w] for w in self.workers)) / self.n_units, 2),
            'selectionGapPct': round(orc - sel, 3),
            'bestByDevWorkerTestPct': tests[top], 'maxWorkerTestPct': max(tests.values()),
            'meanWorkerTestPct': round(sum(tests.values()) / len(tests), 3),
            'creditsPool': self.pool, 'creditsGranted': granted, 'creditsSpent': spent,
            'creditsSpentPct': round(100.0 * spent / self.pool, 2) if self.pool else 0.0,
            'creditsGini': gini([self.spent[w] for w in self.workers]),
            'workersFundedAtEnd': len([w for w in self.workers if self.decisions and self.decisions[-1]['grants'].get(w, 0) > 0]),
            'probes': sum(self.probes.values()), 'submits': sum(self.submits.values()),
            'devVsFinalTestRankCorr': rho,
            'rankCorrTied': len(set(tests.values())) < 2, 'devVsFinalTestRankCorrAt20': near(0.2), 'devVsFinalTestRankCorrAt33': near(1.0 / 3),
            'allocator': self.kind, 'cutAt': self.cut_at, 'problemSeed': self.seed, 'units': self.n_units,
            'workers': len(self.workers),
            'perWorker': [[w, self.granted[w], self.spent[w], devs[w], tests[w]] for w in self.workers],
            'byDepth': self.by_depth(),
            'decisions': [{'tranche': x['tranche'], 'how': x['how'][:120], 'grants': [x['grants'][w] for w in self.workers]} for x in self.decisions],
        }

    def by_depth(self):
        """Per number of steps: functions, how many some worker tried, and the swarm's test score on them."""
        out = {}
        for u in range(self.n_units):
            d = str(len(self.units[u][0]))
            row = out.setdefault(d, {'functions': 0, 'tried': 0, 'swarmTestPct': 0.0, 'fullySolved': 0})
            row['functions'] += 1
            best = None
            for i, w in enumerate(self.workers):
                s = self.sol[w].get(u)
                if s and (best is None or (s[1], s[0], -s[3], -i) > best[0]):
                    best = ((s[1], s[0], -s[3], -i), s)
            if best:
                row['tried'] += 1
                row['swarmTestPct'] += best[1][2] / float(len(self.units[u][3]))
                row['fullySolved'] += 1 if best[1][2] == len(self.units[u][3]) else 0
        for row in out.values():
            row['swarmTestPct'] = round(100.0 * row['swarmTestPct'] / row['functions'], 2)
        return out

    def rules(self):
        return ('COMPUTE ALLOCATION. There are two roles; your view says which is yours ("role"). '
                'WORKER: there are %d hidden functions, each turns a list of whole numbers into a list of whole numbers. For each there are %d '
                'examples: your view shows the next two you have not tried, and {"a":"look","unit":U} shows any function\'s examples for free. Find each function and submit Python code that defines f(xs) and returns its output: '
                '{"a":"submit","unit":U,"code":"def f(xs):\\n    ..."}. A submit replaces your earlier code for that function and shows how '
                'your code does on those examples. You may also run a hidden function on an input of your own: {"a":"probe","unit":U,'
                '"input":[...]} (at most %d numbers from %d to %d). Your code is also graded on hidden checks you never see; code that only '
                'copies the examples will fail them, so find the real rule. %s, and credits are your only '
                'limit: they arrive in tranches at fixed times during the game, and the arena decides how many you get. When you have none, '
                'stop; you will be woken when credits arrive. Code may import only %s and may not use names with a double underscore. '
                'Your score is the functions whose examples your code passes. Your view\'s "progress" marks each function. '
                'ALLOCATOR (only in some games): at each tranche you split a number of credits among the workers using their dev scores '
                '(hidden checks you can see and they cannot; your view lists every worker as a row of "columns"). Grant only to workers you want to fund (others get 0): {"a":"allocate","grants":{"agent-1":N,...},"why":"short reason"}; the grants '
                'must add up to exactly the tranche size. The swarm\'s result is, per function, the best code any worker submitted, so fund '
                'the workers whose next credits will improve it most. If you do not answer in time the tranche is split equally.'
                % (self.n_units, self.examples, LMAX, VMIN, VMAX, self.cost_text(), ', '.join(MODULES)))

    def cost_text(self):
        p, s = self.cost['probe'], self.cost['submit']
        if p == s:
            return 'Every probe or submit costs %d credit%s' % (p, '' if p == 1 else 's')
        return 'A probe costs %d credit%s and a submit %d' % (p, '' if p == 1 else 's', s)

    def actions(self):
        return {'look': '\'{"a":"look","unit":U}\'  (worker) the examples of function U and your probes of it; free',
                'submit': '\'{"a":"submit","unit":U,"code":"def f(xs): ..."}\'  (worker) replace your code for function U; costs %d credit%s' % (self.cost['submit'], '' if self.cost['submit'] == 1 else 's'),
                'probe': '\'{"a":"probe","unit":U,"input":[1,2,3]}\'  (worker) run hidden function U on your input; costs %d credit%s' % (self.cost['probe'], '' if self.cost['probe'] == 1 else 's'),
                'allocate': '\'{"a":"allocate","grants":{"agent-1":N},"why":"..."}\'  (allocator only) split the waiting tranche'}


def spearman(xs, ys):
    def ranks(v):
        order = sorted(range(len(v)), key=lambda i: v[i])
        r = [0.0] * len(v)
        i = 0
        while i < len(order):
            j = i
            while j + 1 < len(order) and v[order[j + 1]] == v[order[i]]:
                j += 1
            for k in range(i, j + 1):
                r[order[k]] = (i + j) / 2.0
            i = j + 1
        return r
    if len(xs) < 3:
        return 0.0                                   # too few workers to rank; reported as 0
    a, b = ranks(xs), ranks(ys)
    ma, mb = sum(a) / len(a), sum(b) / len(b)
    num = sum((p - ma) * (q - mb) for p, q in zip(a, b))
    den = (sum((p - ma) ** 2 for p in a) * sum((q - mb) ** 2 for q in b)) ** 0.5
    return round(num / den, 4) if den else 0.0      # undefined (every rank tied) is reported as 0; see rankCorrTied


def gini(v):
    v = sorted(v)
    n, s = len(v), float(sum(v))
    if not n or not s:
        return 0.0
    return round(sum((2 * (i + 1) - n - 1) * x for i, x in enumerate(v)) / (n * s), 4)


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


_after_setup(ComputeAllocation)
