"""Bounded private patch submissions for independently graded CooperBench runs.

The world records bytes and their digest, never executes a repository or awards
correctness points. An external grader consumes authenticated, replayed append
events followed by a matching submit event. Agent views expose only their own
submission; task descriptions and repository files are supplied by the guest
image rather than public world parameters. Communication uses engine channels.

With the knob `sharing` set to 1, each agent may also publish a working draft
(`share`) that the other agents can read chunk by chunk (`peek`). Drafts are a
separate record from submissions: they are never graded, and a draft's events
(`task.shared`) are not patch events.
"""

from __future__ import annotations

import hashlib

from ..world import MAX_DATA, Json, World
from ..world import size as json_size


class CooperBench(World):
    name = "cooperbench"
    unit = "ungraded"
    scale = 1
    defaults = {"maxPatchBytes": 65536, "chunkBytes": 1024, "maxChunks": 128, "sharing": 0}
    budget = {"actions": 256, "perSecond": 20, "burst": 32}

    def setup(self) -> None:
        self.chunks: dict[str, list[str]] = {agent: [] for agent in self.eng.agents}
        self.sizes = {agent: 0 for agent in self.eng.agents}
        self.submitted: dict[str, str] = {}
        self.changed: str | None = None
        # Working drafts, readable by the other agents when sharing is on. rev counts an agent's drafts.
        self.drafts: dict[str, list[str]] = {agent: [] for agent in self.eng.agents}
        self.revs = {agent: 0 for agent in self.eng.agents}

    def shared(self, agent: str) -> dict[str, Json]:
        return {"rev": self.revs[agent], "chunks": len(self.drafts[agent]),
                "bytes": sum(len(c.encode("utf-8")) for c in self.drafts[agent]),
                "handedIn": agent in self.submitted}

    def share(self, agent: str, body: dict[str, Json]) -> tuple[bool, dict[str, Json] | str]:
        """Index 0 starts a new draft, replacing the previous one; later indexes append in order."""
        if not self.p["sharing"]:
            return False, "sharing is off in this game"
        if set(body) != {"a", "index", "text"}:
            return False, "share requires exactly a, index and text"
        index, text = body["index"], body["text"]
        if type(index) is not int or index < 0:
            return False, "index must be a nonnegative integer"
        if not isinstance(text, str) or "\x00" in text:
            return False, "text must be UTF-8 without NUL"
        try:
            size = len(text.encode("utf-8"))
        except UnicodeEncodeError:
            return False, "text must be UTF-8 without NUL"
        if size > self.p["chunkBytes"]:
            return False, "chunk byte limit exceeded"
        draft = [] if index == 0 else self.drafts[agent]
        if index != len(draft):
            return False, "chunk index is out of order"
        if index >= self.p["maxChunks"]:
            return False, "chunk count limit exceeded"
        if sum(len(c.encode("utf-8")) for c in draft) + size > self.p["maxPatchBytes"]:
            return False, "patch byte limit exceeded"
        if index == 0:
            self.revs[agent] += 1
            self.drafts[agent] = draft
        if text:
            draft.append(text)
        self.eng.emit(agent, "task.shared", {"rev": self.revs[agent], "index": index, "bytes": size})
        return True, {"shared": self.shared(agent)}

    def peek(self, agent: str, body: dict[str, Json]) -> tuple[bool, dict[str, Json] | str]:
        if not self.p["sharing"]:
            return False, "sharing is off in this game"
        if set(body) != {"a", "agent", "index"}:
            return False, "peek requires exactly a, agent and index"
        other, index = body["agent"], body["index"]
        if not isinstance(other, str) or other not in self.drafts:
            return False, "unknown agent"
        if type(index) is not int or not 0 <= index < len(self.drafts[other]):
            return False, "no such chunk"
        return True, {"agent": other, "index": index, "text": self.drafts[other][index], "shared": self.shared(other)}

    def digest(self, agent: str) -> str:
        return hashlib.sha256("".join(self.chunks[agent]).encode("utf-8")).hexdigest()

    def summary(self, agent: str) -> dict[str, Json]:
        return {
            "status": "submitted" if agent in self.submitted else "draft",
            "chunks": len(self.chunks[agent]),
            "bytes": self.sizes[agent],
            "sha256": self.digest(agent),
        }

    def act(self, t: int, agent: str, action: str, body: dict[str, Json]) -> tuple[bool, dict[str, Json] | str]:
        if action == "append":
            return self.append(agent, body)
        if action == "submit":
            return self.submit(agent, body)
        if action == "share":
            return self.share(agent, body)
        if action == "peek":
            return self.peek(agent, body)
        return False, f"unknown action {action!r}"

    def append(self, agent: str, body: dict[str, Json]) -> tuple[bool, dict[str, Json] | str]:
        if set(body) != {"a", "index", "text"}:
            return False, "append requires exactly a, index and text"
        if agent in self.submitted:
            return False, "submission is sealed"
        index, text = body["index"], body["text"]
        if type(index) is not int or index < 0:
            return False, "index must be a nonnegative integer"
        if not isinstance(text, str) or not text or "\x00" in text:
            return False, "text must be nonempty UTF-8 without NUL"
        try:
            size = len(text.encode("utf-8"))
        except UnicodeEncodeError:
            return False, "text must be nonempty UTF-8 without NUL"
        if size > self.p["chunkBytes"]:
            return False, "chunk byte limit exceeded"
        data = {"index": index, "text": text, "bytes": size}
        # JSON escaping can expand a byte-bounded chunk. Refuse before mutating so
        # an oversized event never closes the world after accepting partial state.
        if json_size(data) > MAX_DATA:
            return False, "encoded chunk event limit exceeded"
        chunks = self.chunks[agent]
        # Exact retries acknowledge the existing bytes without adding a second event.
        if index < len(chunks):
            if chunks[index] == text:
                return True, {"duplicate": True, "submission": self.summary(agent)}
            return False, "chunk index already contains different bytes"
        if index != len(chunks):
            return False, "chunk index is out of order"
        if len(chunks) >= self.p["maxChunks"]:
            return False, "chunk count limit exceeded"
        if self.sizes[agent] + size > self.p["maxPatchBytes"]:
            return False, "patch byte limit exceeded"
        chunks.append(text)
        self.sizes[agent] += size
        self.changed = agent
        self.eng.emit(
            agent,
            "task.patch.append",
            data,
            wake=[(agent, "mine")],
        )
        return True, {"duplicate": False, "submission": self.summary(agent)}

    def submit(self, agent: str, body: dict[str, Json]) -> tuple[bool, dict[str, Json] | str]:
        if set(body) != {"a", "sha256"}:
            return False, "submit requires exactly a and sha256"
        digest = body["sha256"]
        if not isinstance(digest, str) or digest != self.digest(agent):
            return False, "submission digest does not match recorded bytes"
        if agent in self.submitted:
            return True, {"duplicate": True, "submission": self.summary(agent)}
        # An empty submission is valid transport evidence but will fail grading.
        self.submitted[agent] = digest
        self.changed = agent
        self.eng.emit(agent, "task.patch.submit", self.summary(agent), wake=[(agent, "mine")])
        return True, {"duplicate": False, "submission": self.summary(agent)}

    def view(self, agent: str, t: int) -> dict[str, Json]:
        view: dict[str, Json] = {"submission": self.summary(agent), "submissionLimits": dict(self.p)}
        if self.p["sharing"]:
            view["shared"] = {a: self.shared(a) for a in self.eng.agents}
        return view

    def final(self) -> dict[str, Json]:
        return {
            "grading": "external-required",
            "submissions": {agent: self.summary(agent) for agent in self.eng.agents},
        }

    def state(self) -> dict[str, Json]:
        # Observer metadata only: patch text remains in the authoritative event log.
        return self.final()

    def diff(self) -> dict[str, Json] | None:
        agent, self.changed = self.changed, None
        return {"submissions": {agent: self.summary(agent)}} if agent is not None else None

    def rules(self) -> str:
        return (
            "COOPERBENCH. Implement the feature description supplied in the private repository workspace. "
            "Submit a UTF-8 git diff in ordered append chunks, then seal it with its SHA-256 digest. "
            "A sealed submission cannot change. Only the independent hidden-test grader determines correctness; "
            "the world score stays zero. Another agent's patch is not visible through this world. "
            "Messages, when enabled, use the engine's communication channel."
        )

    def actions(self) -> dict[str, str]:
        return {
            "append": '{"a":"append","index":0,"text":"..."} appends the next patch chunk',
            "submit": '{"a":"submit","sha256":"..."} seals the recorded patch bytes',
            "share": (
                '{"a":"share","index":0,"text":"..."} publishes a working draft chunk (index 0 starts a new draft)'
            ),
            "peek": '{"a":"peek","agent":"agent-2","index":0} reads one chunk of another agent\'s draft',
        }

    def stub_move(self, agent: str, view: dict[str, Json], policy: str) -> dict[str, Json] | None:
        submission = view.get("submission", {})
        if submission.get("status") == "submitted":
            return None
        if submission.get("chunks") == 0:
            return {"a": "append", "index": 0, "text": "model-free transport fixture\n"}
        return {"a": "submit", "sha256": submission["sha256"]}
