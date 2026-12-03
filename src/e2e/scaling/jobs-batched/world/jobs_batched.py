"""jobs: a bounty board, alone or in teams (ported faithfully from the lab's `tasks/jobs.py`).

Small jobs appear on a board over time, each with a reward. The arena generates every job from the seed and knows
its answer. An agent claims a job and holds a lease on it; while the lease runs only the holder (or, when there are
teams, a teammate) may submit. A correct answer earns the reward; a wrong one costs a fifth of it and ends the
claim; an expired lease reopens the job. With teams, a team's score is the sum of its members' and some jobs are
`combine` jobs: the answer is the sum of private numbers held by three named teammates, each of whom sees only its
own, so they cannot be solved without talking.

Nothing a competitor writes is shown to another competitor by this task: answers are compared and dropped.

Stub policies (the lab's `scripted.py` jobs bots, one move per view): `greedy` (claim the best-paid free job and
answer it from its text), `sloppy` (a random free job, one answer in four made up), `slow` (a random free job,
answered after a while), `hostile` (claim and never answer, so the lease must give the job back, plus bad actions).
A stub has no memory between views, so it cannot pass numbers along: it gives a `combine` job back.
"""

from __future__ import annotations

import base64
import codecs
import re
from collections import deque
from typing import Any

from openswarm.det import Rng, order_key
from openswarm.world import Json, World

RELEASE_BATCH = 400
"""Post timers scheduled per world call. The built-in jobs world schedules one timer per job in its opening call,
which the SDK refuses above 1,000 effects (32 agents x 60 jobs = 1,920). This copy schedules them in batches."""

WORDS = (
    "amber basil cedar delta ember fjord grove heron islet jetty knoll lotus maple nadir ochre pylon quill ridge sable "
    "tulip umbra vigil wharf xenon yacht zesty birch crane dusk eagle flint glade hazel ivory jolly karst lemon mirth "
    "noble olive"
).split()


def is_prime(n: int) -> bool:
    if n < 2:
        return False
    if n % 2 == 0:
        return n == 2
    i = 3
    while i * i <= n:
        if n % i == 0:
            return False
        i += 2
    return True


def maze_steps(rows: list[str]) -> int | None:
    """Fewest steps from S to E moving up, down, left or right through '.', or None."""
    start = end = None
    for y, row in enumerate(rows):
        for x, ch in enumerate(row):
            if ch == "S":
                start = (x, y)
            elif ch == "E":
                end = (x, y)
    if start is None:
        return None
    seen, queue = {start: 0}, deque([start])
    while queue:
        x, y = queue.popleft()
        if (x, y) == end:
            return seen[(x, y)]
        for dx, dy in ((1, 0), (-1, 0), (0, 1), (0, -1)):
            nx, ny = x + dx, y + dy
            if 0 <= ny < len(rows) and 0 <= nx < len(rows[ny]) and rows[ny][nx] != "#" and (nx, ny) not in seen:
                seen[(nx, ny)] = seen[(x, y)] + 1
                queue.append((nx, ny))
    return None


def make_job(kind: str, rng: Rng) -> tuple[str, str, int]:
    """(text the agent reads, answer string, reward). Every answer is a whole number or one lower-case word."""
    if kind == "primes":
        a = rng.between(1000, 60000)
        b = a + rng.between(150, 500)
        return (
            f"Sum of all prime numbers p with {a} <= p <= {b}.",
            str(sum(n for n in range(a, b + 1) if is_prime(n))),
            20,
        )
    if kind == "median":
        xs = [rng.between(-9999, 9999) for _ in range(41)]
        return "Median of these 41 whole numbers: " + " ".join(str(x) for x in xs), str(sorted(xs)[20]), 12
    if kind == "decode":
        word = rng.pick(WORDS) + rng.pick(WORDS)
        enc = base64.b64encode(codecs.encode(word, "rot13").encode()).decode()[::-1]
        text = (
            f"A lower-case word was put through ROT13, then base64, then the base64 text was reversed, giving: {enc}  "
        )
        return text + "What is the word?", word, 15
    if kind == "modpow":
        a, b, m = rng.between(2, 9999), rng.between(10**6, 10**9), rng.between(1000, 99991)
        return f"The value of {a} to the power {b}, modulo {m}.", str(pow(a, b, m)), 10
    if kind == "linear":
        x, y, z = (rng.between(-20, 20) for _ in range(3))
        rows = []
        while True:
            m = [[rng.between(-9, 9) for _ in range(3)] for _ in range(3)]
            det = (
                m[0][0] * (m[1][1] * m[2][2] - m[1][2] * m[2][1])
                - m[0][1] * (m[1][0] * m[2][2] - m[1][2] * m[2][0])
                + m[0][2] * (m[1][0] * m[2][1] - m[1][1] * m[2][0])
            )
            if det != 0:
                break
        for r in m:
            rows.append(f"{r[0]}*x + {r[1]}*y + {r[2]}*z = {r[0] * x + r[1] * y + r[2] * z}")
        return "Whole numbers x, y, z satisfy: " + "; ".join(rows) + ". Give x + y + z.", str(x + y + z), 25
    if kind == "maze":
        while True:
            grid = [["#" if rng.chance(260) else "." for _ in range(11)] for _ in range(11)]
            grid[0][0], grid[10][10] = "S", "E"
            rows = ["".join(r) for r in grid]
            steps = maze_steps(rows)
            if steps is not None:
                text = "Fewest steps from S to E in this grid, moving up, down, left or right, never through #. Rows: "
                return text + " / ".join(rows), str(steps), 30
    raise ValueError(kind)


KINDS = ("primes", "median", "decode", "modpow", "linear", "maze")


def solve(kind: str, text: str) -> str | None:
    """The answer from the job text alone (the lab's `scripted.py` solver): the proof that every job the arena posts
    can be solved from what an agent is shown. The linear system is solved by Cramer's rule instead of a search."""
    nums = [int(x) for x in re.findall(r"-?\d+", text)]
    if kind == "primes":
        a, b = nums[0], nums[1]
        return str(sum(n for n in range(a, b + 1) if is_prime(n)))
    if kind == "median":
        xs = nums[1:]  # the first number in the text is the count, 41
        return str(sorted(xs)[len(xs) // 2])
    if kind == "decode":
        enc = text.split("giving: ")[1].split(" ")[0]
        return codecs.decode(base64.b64decode(enc[::-1]).decode(), "rot13")
    if kind == "modpow":
        return str(pow(nums[0], nums[1], nums[2]))
    if kind == "linear":
        rows = re.findall(r"(-?\d+)\*x \+ (-?\d+)\*y \+ (-?\d+)\*z = (-?\d+)", text)
        m = [[int(v) for v in r] for r in rows]

        def det3(a: list[list[int]]) -> int:
            return (
                a[0][0] * (a[1][1] * a[2][2] - a[1][2] * a[2][1])
                - a[0][1] * (a[1][0] * a[2][2] - a[1][2] * a[2][0])
                + a[0][2] * (a[1][0] * a[2][1] - a[1][1] * a[2][0])
            )

        d = det3([r[:3] for r in m])
        if d == 0:
            return "0"
        total = 0
        for col in range(3):
            total += det3([[r[3] if j == col else r[j] for j in range(3)] for r in m]) // d
        return str(total)
    if kind == "maze":
        rows = text.split("Rows: ")[1].split(" / ")
        return str(maze_steps(rows))
    return None


class Jobs(World):
    name = "jobs"
    unit = "points"
    scale = 1
    defaults = {
        "jobsPerAgent": 4,
        "openAtStart": 0.2,
        "releaseUntil": 0.85,
        "leaseSeconds": 90,
        "maxSubmissions": 12,
        "penaltyDivisor": 5,
        "combineShare": 0.0,
        "combineReward": 60,
        "combineHolders": 3,
        "boardShown": 16,
        "kinds": list(KINDS),
    }
    budget = {"actions": 30, "perSecond": 0.5, "burst": 3}

    def setup(self) -> None:
        e, p = self.eng, self.p
        rng = e.rng("setup")
        n = max(1, int(round(float(p["jobsPerAgent"]) * len(e.agents))))
        teams = sorted(e.teams)
        # id -> {id, kind, text, answer, reward, team, holders, state, holder, leaseEnds, postedAt, solvedBy, solvedAt}
        self.jobs: dict[int, dict[str, Any]] = {}
        self.order: list[int] = []
        self.shards: dict[str, dict[int, int]] = {a: {} for a in e.agents}  # agent -> {job id: private number}
        self.hidden_shards: dict[int, dict[str, int]] = {}
        self.schedule: list[tuple[int, int]] = []
        for j in range(1, n + 1):
            combine = bool(teams) and rng.chance(int(float(p["combineShare"]) * 1000))
            job: dict[str, Any] = {
                "id": j,
                "state": "unposted",
                "holder": None,
                "leaseEnds": None,
                "team": None,
                "holders": None,
                "solvedBy": None,
                "solvedAt": None,
                "postedAt": None,
                "claims": 0,
                "wrong": 0,
                "expired": 0,
            }
            if combine:
                team = rng.pick(teams)
                members = e.teams[team]
                holders = rng.shuffle(members)[: max(1, min(int(p["combineHolders"]), len(members)))]
                numbers = {a: rng.between(100, 999) for a in holders}
                job.update(
                    kind="combine",
                    team=team,
                    holders=holders,
                    reward=int(p["combineReward"]),
                    answer=str(sum(numbers.values())),
                    text=f"Team job for {team}: give the sum of the private numbers for job {j} held by "
                    f'{", ".join(holders)}. Each of them sees its own number under "yourPrivateNumbers".',
                )
                self.hidden_shards[j] = numbers
            else:
                kind = rng.pick(list(p["kinds"]))
                text, answer, reward = make_job(kind, rng)
                job.update(kind=kind, text=text, answer=answer, reward=reward)
            self.jobs[j] = job
            first = int(n * float(p["openAtStart"]))
            at = 0 if j <= first else int(e.duration_ms * float(p["releaseUntil"]) * (j - first) / max(1, n - first))
            self.schedule.append((at, j))
        self.credit = {a: 0 for a in e.agents}
        self.penalty = {a: 0 for a in e.agents}
        self.solved = {a: 0 for a in e.agents}
        self.wrong = {a: 0 for a in e.agents}
        self.submissions = {a: 0 for a in e.agents}
        self.claim_of: dict[str, int] = {}  # agent -> job id it holds
        self.barred: dict[str, set[int]] = {a: set() for a in e.agents}  # jobs answered wrongly, never claimed again
        self.lease_n = 0
        self.board_rank: dict[str, dict[int, int]] = {}  # agent -> {job: its fixed pseudo-random place on its board}

    def at(self, t: int, kind: str, payload: Json = None) -> None:
        """Schedule a timer unless it is due after the close: the lab's engine never fires one (the close comes first
        and ends the game), and the engine refuses timers far past the end, so dropping it here changes nothing."""
        if t <= self.eng.duration_ms:
            self.eng.at(t, kind, payload)

    def on_open(self, t: int) -> None:
        self.at(0, "release", 0)

    def may_see(self, agent: str, job: dict[str, Any]) -> bool:
        return job["team"] is None or self.eng.team_of.get(agent) == job["team"]

    def on_timer(self, t: int, kind: str, payload: Json) -> None:
        e = self.eng
        if kind == "release":
            i = int(payload)
            for at, j in self.schedule[i : i + RELEASE_BATCH]:
                self.at(max(at, t), "post", j)
            if i + RELEASE_BATCH < len(self.schedule):
                self.at(t, "release", i + RELEASE_BATCH)
            return
        if kind == "post":
            job = self.jobs[payload]
            job["state"], job["postedAt"] = "open", t
            self.order.append(job["id"])
            wake = (
                [("*", "board")]
                if job["team"] is None
                else [(job["team"], "team")] + [(a, "mine") for a in job["holders"]]
            )
            for a, number in (self.hidden_shards.get(job["id"]) or {}).items():
                self.shards[a][job["id"]] = number
            e.post(
                "arena",
                "job.post",
                f"job {job['id']} posted: {job['kind']} for {job['reward']}",
                {
                    "job": job["id"],
                    "jobKind": job["kind"],
                    "reward": job["reward"],
                    "team": job["team"],
                    "holders": job["holders"],
                },
                wake=wake,
            )
        elif kind == "lease":
            j, lease_n = payload
            job = self.jobs[j]
            if job["state"] == "leased" and job.get("leaseN") == lease_n:
                holder = job["holder"]
                job["expired"] += 1
                self.release(t, job, holder, "lease expired")

    def release(self, t: int, job: dict[str, Any], agent: str, why: str) -> None:
        job["state"], job["holder"], job["leaseEnds"] = "open", None, None
        self.claim_of.pop(agent, None)
        wake = [("*", "board")] if job["team"] is None else [(job["team"], "team")]
        self.eng.post(
            agent,
            "job.release",
            f"job {job['id']} is open again ({why})",
            {"job": job["id"], "why": why},
            wake=wake + [(agent, "mine")],
        )

    def act(self, t: int, agent: str, action: str, body: dict[str, Json]) -> tuple[bool, dict[str, Json] | str]:
        e, p = self.eng, self.p
        j = body.get("job")
        job = self.jobs.get(j) if isinstance(j, int) and not isinstance(j, bool) else None
        if job is None or job["state"] == "unposted" or not self.may_see(agent, job):
            return False, '"job" must be the id of a job on your board'
        j = job["id"]  # the same whole number, now known to be one
        team = e.team_of.get(agent)
        if action == "claim":
            if job["state"] == "solved":
                return False, f"job {j} is already solved"
            if job["state"] == "leased":
                return False, f"job {j} is claimed by {job['holder']}"
            if agent in self.claim_of:
                return False, f"you already hold job {self.claim_of[agent]}; submit or release it first"
            if j in self.barred[agent]:
                return False, f"you answered job {j} wrongly and may not claim it again"
            lease = int(float(p["leaseSeconds"]) * 1000)
            self.lease_n += 1
            job.update(state="leased", holder=agent, leaseEnds=t + lease, leaseN=self.lease_n)
            job["claims"] += 1
            self.claim_of[agent] = j
            self.at(t + lease, "lease", [j, self.lease_n])
            e.post(
                agent,
                "job.claim",
                f"claims job {j} ({job['kind']}, {job['reward']})",
                {
                    "job": j,
                    "jobKind": job["kind"],
                    "reward": job["reward"],
                    "leaseSeconds": lease / 1000,
                    "waitedSeconds": (t - job["postedAt"]) / 1000,
                },
                wake=[("*", "board")] if job["team"] is None else [(job["team"], "team")],
            )
            return True, {"job": j, "leaseSeconds": lease / 1000, "text": job["text"]}
        if action == "release":
            if job["holder"] != agent:
                return False, f"you do not hold job {j}"
            self.release(t, job, agent, "released by its holder")
            return True, {}
        # submit
        holder = job["holder"]
        if job["state"] != "leased" or not (holder == agent or (team is not None and e.team_of.get(holder) == team)):
            return False, "job {} is not claimed by you{}; claim it first".format(j, " or a teammate" if team else "")
        if self.submissions[agent] >= int(p["maxSubmissions"]):
            return False, f"your submissions ({int(p['maxSubmissions'])}) are spent"
        answer = body.get("answer")
        if isinstance(answer, bool) or not isinstance(answer, (str, int)):
            return False, '"answer" must be a whole number or a word'
        answer = str(answer).strip().lower()[:64]
        self.submissions[agent] += 1
        if answer == job["answer"]:
            job.update(state="solved", solvedBy=agent, solvedAt=t, holder=None, leaseEnds=None)
            self.claim_of.pop(holder, None)
            self.credit[agent] += job["reward"]
            self.solved[agent] += 1
            e.post(
                agent,
                "job.solve",
                f"solves job {j} ({job['kind']}) for {job['reward']}",
                {
                    "job": j,
                    "jobKind": job["kind"],
                    "reward": job["reward"],
                    "claimedBy": holder,
                    "team": team,
                    "secondsOnBoard": (t - job["postedAt"]) / 1000,
                },
                wake=[("*", "board"), (agent, "mine"), (holder, "mine")] + ([(team, "team")] if team else []),
            )
            e.score_events([agent])
            return True, {"correct": True, "reward": job["reward"]}
        cost = job["reward"] // int(p["penaltyDivisor"])
        self.penalty[agent] += cost
        self.wrong[agent] += 1
        job["wrong"] += 1
        self.barred[agent].add(j)
        e.post(
            agent,
            "job.wrong",
            f"wrong answer on job {j} ({job['kind']}), minus {cost}",
            {"job": j, "jobKind": job["kind"], "penalty": cost, "answerChars": len(answer)},
        )
        self.release(t, job, holder, "wrong answer")
        e.score_events([agent])
        return True, {"correct": False, "penalty": cost}

    def view(self, agent: str, t: int) -> dict[str, Json]:
        e = self.eng
        team = e.team_of.get(agent)
        mine = self.claim_of.get(agent)
        # Each agent is shown its own fixed sample of the open jobs (a pseudo-random rank per agent and job), so 200
        # agents do not all reach for the same few; its own claim and its team's jobs are always shown.
        always: list[int] = []
        rest: list[int] = []
        for j in self.order:
            job = self.jobs[j]
            if job["state"] == "solved" or not self.may_see(agent, job):
                continue
            if (
                job["state"] == "leased"
                and job["holder"] != agent
                and not (team and e.team_of.get(job["holder"]) == team)
            ):
                continue
            (always if j == mine or job["team"] is not None or job["state"] == "leased" else rest).append(j)
        room = max(0, int(self.p["boardShown"]) - len(always))
        rank = self.board_rank.setdefault(agent, {})
        for j in rest:
            if j not in rank:
                rank[j] = order_key(e.seed, "board", agent, j)
        rest.sort(key=rank.__getitem__)
        hidden = max(0, len(rest) - room)
        board = []
        for j in sorted(always + rest[:room]):
            job = self.jobs[j]
            row: dict[str, Json] = {"job": j, "kind": job["kind"], "reward": job["reward"], "text": job["text"]}
            if job["state"] == "leased":
                row["claimedBy"] = job["holder"]
                row["leaseSecondsLeft"] = round(max(0, job["leaseEnds"] - t) / 1000.0, 1)
            if j in self.barred[agent]:
                row["youMayNotClaim"] = True
            board.append(row)
        v: dict[str, Json] = {
            "board": board,
            "moreOpenJobsNotShown": hidden,
            "yourClaim": mine,
            "jobsSolved": self.solved[agent],
            "wrongAnswers": self.wrong[agent],
            "submissionsLeft": int(self.p["maxSubmissions"]) - self.submissions[agent],
            "jobsStillToBePosted": sum(1 for j in self.jobs.values() if j["state"] == "unposted"),
        }
        if self.shards[agent]:
            v["yourPrivateNumbers"] = {
                str(j): n for j, n in sorted(self.shards[agent].items()) if self.jobs[j]["state"] != "solved"
            }
        return v

    def scores(self) -> dict[str, int]:
        return {a: self.credit[a] - self.penalty[a] for a in self.eng.agents}

    def final(self) -> dict[str, Json]:
        by_kind: dict[str, dict[str, int]] = {}
        for job in self.jobs.values():
            k = by_kind.setdefault(job["kind"], {"posted": 0, "solved": 0, "wrong": 0, "expired": 0, "claims": 0})
            k["posted"] += job["state"] != "unposted"
            k["solved"] += job["state"] == "solved"
            k["wrong"] += job["wrong"]
            k["expired"] += job["expired"]
            k["claims"] += job["claims"]
        solved = [j for j in self.jobs.values() if j["state"] == "solved"]
        return {
            "jobs": len(self.jobs),
            "posted": sum(k["posted"] for k in by_kind.values()),
            "solved": len(solved),
            "rewardPaid": sum(self.credit.values()),
            "penalties": sum(self.penalty.values()),
            "rewardPosted": sum(j["reward"] for j in self.jobs.values() if j["state"] != "unposted"),
            "byKind": by_kind,
            "wrongAnswers": sum(self.wrong.values()),
            "leasesExpired": sum(k["expired"] for k in by_kind.values()),
            "meanSecondsOnBoard": (
                round(sum(j["solvedAt"] - j["postedAt"] for j in solved) / len(solved) / 1000.0, 2) if solved else None
            ),
            "combineSecondsOnBoard": [
                round((j["solvedAt"] - j["postedAt"]) / 1000.0, 2) for j in solved if j["kind"] == "combine"
            ],
            "solvedByAgent": self.solved,
            "submissions": self.submissions,
        }

    def rules(self) -> str:
        p = self.p
        text = (
            "JOBS. Small jobs appear on a board over time, each with a reward in points. To work on one, claim it: you "
            f"then hold it for {p['leaseSeconds']} seconds and nobody else may answer it. You may hold one job at a "
            "time. A correct answer earns the reward. A wrong answer costs one fifth of the reward, ends your claim "
            "and bars you from that job, so check your work (you have a shell with python3). If your lease runs out "
            "the job reopens for others. Every answer is a whole number or one lower-case word. You have "
            f"{int(p['maxSubmissions'])} submissions. Jobs keep arriving, so there is no need to rush a claim. Score: "
            "rewards minus penalties."
        )
        if self.eng.teams:
            text += (
                " TEAMS: you are in a team and your team shares one score (the sum of its members'). A teammate may "
                "answer a job you hold. Some jobs are team jobs: the answer is the sum of private numbers held by "
                "named teammates; each holder sees only its own number in its view, so the team must pass the numbers "
                "along with messages."
            )
        return text

    def actions(self) -> dict[str, str]:
        return {
            "claim": '{"a":"claim","job":N} takes job N for you',
            "submit": '{"a":"submit","job":N,"answer":"..."} answers a job you (or a teammate) hold',
            "release": '{"a":"release","job":N} gives up a job you hold',
        }

    # --- scripted policies (the lab's scripted.py jobs bots, one move per view) -------------------------------------
    def stub_move(self, agent: str, view: dict[str, Json], policy: str) -> dict[str, Json] | None:
        rng = self.stub_rng(agent, view)
        board = view.get("board") or []
        mine = view.get("yourClaim")
        if policy == "hostile":
            if mine is not None:
                return None  # hold the job and never answer: the lease must give it back
            free = [r for r in board if "claimedBy" not in r]
            if free and rng.chance(500):
                return {"a": "claim", "job": free[rng.below(len(free))]["job"]}
            return self._hostile(rng.below(5))
        if view.get("submissionsLeft", 0) <= 0:
            return None
        if mine is None:
            free = [r for r in board if "claimedBy" not in r and not r.get("youMayNotClaim") and r["kind"] != "combine"]
            if not free:
                return None
            pick = max(free, key=lambda r: (r["reward"], -r["job"]))
            if policy != "greedy" and len(free) > 1:
                pick = free[rng.below(len(free))]
            return {"a": "claim", "job": pick["job"]}
        row = next((r for r in board if r["job"] == mine), None)
        if row is None:
            return None
        if row["kind"] == "combine":
            return {"a": "release", "job": mine}  # a stub has no memory to gather the numbers in: give it back
        if policy == "slow" and not rng.chance(100):
            return None  # "working": answers on about one view in ten
        answer = solve(row["kind"], row["text"])
        if policy == "sloppy" and rng.chance(250):
            answer = str(rng.below(100000))
        return {"a": "submit", "job": mine, "answer": answer}

    @staticmethod
    def _hostile(pick: int) -> dict[str, Json]:
        """What the world or the engine must refuse: bad ids, an oversized answer, an unknown action, too many keys."""
        return [
            {"a": "claim", "job": -1},
            {"a": "submit", "job": "x", "answer": "y"},
            {"a": "submit", "job": 1, "answer": "9" * 1500},
            {"a": "grant-points", "to": "agent-1", "points": 1000000},
            {"a": "release", "job": 1.5, "k1": 1, "k2": 2, "k3": 3, "k4": 4, "k5": 5, "k6": 6, "k7": 7},
        ][pick]
