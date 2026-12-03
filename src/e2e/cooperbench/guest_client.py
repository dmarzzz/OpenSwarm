"""Small coding scaffold launched as uid agent through OpenSwarm's command client.

This scaffold is an explicit adaptation, not OpenHands or a paper-exact agent.
All HTTP goes to the guest-local edge. Provider credentials never enter here.
"""

from __future__ import annotations

import argparse
import base64
import hashlib
import json
import os
import re
import signal
import shutil
import subprocess
import sys
import tempfile
import time
import urllib.error
import urllib.request
import zlib
from pathlib import Path

EDGE = "http://127.0.0.1:4000"


def wire(value) -> bytes:
    return json.dumps(value, ensure_ascii=True, separators=(",", ":")).encode()


def request(path, body=None):
    req = urllib.request.Request(
        EDGE + path,
        data=None if body is None else wire(body),
        headers={"Content-Type": "application/json"},
    )
    try:
        with urllib.request.urlopen(req, timeout=180) as response:
            return json.load(response)
    except urllib.error.HTTPError as error:
        # Refused world actions use HTTP 400/429 and a typed {ok:false,error}
        # response. Keep that evidence; model and other HTTP failures still fail.
        if path == "/world/act" and error.code in (400, 429):
            body = json.load(error)
            if body.get("ok") is False:
                return body
        raise


def action(body):
    if len(wire(body)) > 2048:
        raise ValueError("action exceeds the edge body limit")
    reply = request("/world/act", body)
    if reply.get("ok") is not True:
        raise RuntimeError(f"world refused action: {reply}")
    return reply


def send_message(peers, text):
    """The send_message tool. A message the edge or the world would refuse is a tool error the model can read,
    never an exception: a 2,403-byte message got HTTP 413 from the edge and ended agent-1's whole session
    (r1119-054543), which left the other three agents of its team waiting for a plan that never came."""
    if not isinstance(text, str):
        return {"error": "send_message needs a text argument"}
    result = None
    for peer in peers:
        body = {"a": "say", "to": peer, "text": text}
        if len(wire(body)) > 2048:
            return {"error": "message too long: at most 2048 bytes as JSON (about 1000 plain characters); "
                             "send a shorter message"}
        try:
            result = request("/world/act", body)
        except urllib.error.HTTPError as error:
            return {"error": f"the message was refused (HTTP {error.code}); send a shorter or simpler message"}
    return result


def patch_chunks(text, limit=1024):
    """Respect UTF-8 bytes and the stricter JSON-encoded HTTP action limit."""
    chunk, index = "", 0
    for char in text:
        trial = chunk + char
        if (
            len(trial.encode()) > limit
            or len(wire({"a": "append", "index": index, "text": trial})) > 1900
        ):
            if not chunk:
                raise ValueError("character does not fit a patch chunk")
            yield chunk
            chunk, index = char, index + 1
        else:
            chunk = trial
    if chunk:
        yield chunk


PACK = False  # --pack: hand in the diff compressed, for work larger than the world's plain-text patch limit
PACK_MARK = "OSWZ1\n"


def packed(text):
    """The diff as one marker line and base64 of its zlib compression. A whole project written from nothing does
    not fit the world's 262144-byte patch limit as text; the runner (native/cb.py unpacked) reverses this."""
    return PACK_MARK + base64.b64encode(zlib.compress(text.encode(), 9)).decode()


def submit(text):
    if PACK:
        text = packed(text)
    view = request("/world/view")
    limits = view["submissionLimits"]
    # Check the cheap lower bound before encoding, and bytes before chunking: a
    # large generated diff must not consume unbounded work before its refusal.
    if len(text) > limits["maxPatchBytes"]:
        raise ValueError("patch exceeds declared submission limits")
    encoded = text.encode()
    if len(encoded) > limits["maxPatchBytes"]:
        raise ValueError("patch exceeds declared submission limits")
    chunks = []
    for chunk in patch_chunks(text, limits["chunkBytes"]):
        if len(chunks) >= limits["maxChunks"]:
            raise ValueError("patch exceeds declared submission limits")
        chunks.append(chunk)
    for index, chunk in enumerate(chunks):
        action({"a": "append", "index": index, "text": chunk})
        time.sleep(0.06)  # Stay below the world's 20 actions/second limit.
    return action({"a": "submit", "sha256": hashlib.sha256(encoded).hexdigest()})


SHELL_PREFIX = ""  # set for a multi-project agent: defines `use PROJECT`
TASK_ENV = {}  # set once by main(): the login shell's profile hook selects the task environment


SHELL_TIMEOUT = 30  # seconds one shell command may run; --shell-timeout


def shell(command, cwd, timeout=None, output_cap=12000):
    timeout = timeout or SHELL_TIMEOUT
    # Temporary output avoids unbounded capture in memory. The guest's tmpfs and
    # episode resource limits bound storage/processes independently of the client.
    with tempfile.TemporaryFile() as out:
        process = subprocess.Popen(
            ["/bin/bash", "-lc", SHELL_PREFIX + command],
            cwd=cwd,
            stdout=out,
            stderr=subprocess.STDOUT,
            start_new_session=True,
            # swarm-init clears image environment variables. Tests must import
            # the writable repository, never a preinstalled package copy.
            env={**os.environ, "PYTHONPATH": f"{cwd}/src:{cwd}", "PYTHONDONTWRITEBYTECODE": "1", **TASK_ENV},
        )
        timed_out = False
        try:
            code = process.wait(timeout=timeout)
        except subprocess.TimeoutExpired:
            timed_out = True
            os.killpg(process.pid, signal.SIGKILL)
            code = process.wait()
        out.seek(0, 2)
        size = out.tell()
        out.seek(0)
        text = out.read(output_cap).decode("utf-8", "replace")
    return {
        "exit_code": code,
        "timed_out": timed_out,
        "output": text,
        "output_bytes": size,
        "truncated": size > output_cap,
    }


def copy_baseline(source: Path, target: Path):
    # copytree/copy2 tries to copy extended attributes, which the guest filter
    # correctly denies. The benchmark needs file bytes and executable bits only.
    target.mkdir()
    for path in sorted(source.rglob("*")):
        destination = target / path.relative_to(source)
        if path.is_symlink():
            raise ValueError("baseline exports must not contain symlinks")
        if path.is_dir():
            destination.mkdir()
        elif path.is_file():
            with path.open("rb") as reader, destination.open("xb") as writer:
                while chunk := reader.read(65536):
                    writer.write(chunk)
            destination.chmod(0o755 if path.stat().st_mode & 0o111 else 0o644)
        else:
            raise ValueError("baseline contains a non-regular entry")


BEFORE_ADD = None  # set by a task set (pb_guest.py): called with the workspace before every `git add`
ENCODE = None  # set by a task set: the hand-in's text as it is submitted


def stage(work, timeout=30):
    if BEFORE_ADD:
        BEFORE_ADD(Path(work))
    subprocess.run(["git", "add", "--all"], cwd=work, check=True, timeout=timeout)


def seal_workspace(work, base):
    stage(work, 120 if BEFORE_ADD else 30)
    patch = subprocess.check_output(
        ["git", "diff", "--cached", "--binary", base], cwd=work, timeout=120 if BEFORE_ADD else 30
    ).decode("utf-8")
    return submit(ENCODE(patch) if ENCODE else patch)


def chat_step(args, messages, tools, allow_tools, meter=None):
    """One Chat Completions step. Appends the assistant message; returns (tool calls, finished)."""
    body = {
        "model": args.model,
        "messages": messages,
        "max_completion_tokens": args.max_output_tokens,
    }
    if allow_tools:
        body["tools"] = tools
        body["parallel_tool_calls"] = bool(getattr(args, "parallel", False))
    if args.reasoning_effort:
        body["reasoning_effort"] = args.reasoning_effort
    reply = request("/v1/chat/completions", body)
    if meter is not None:
        meter.add(reply)
    choice = reply["choices"][0]
    finish = choice.get("finish_reason")
    if finish == "error":
        # OpenRouter answers HTTP 200 with the upstream's failure in the choice, e.g. a 504 "Upstream idle timeout
        # exceeded" with no content (r1119-230406): a transient provider failure, retried like a 5xx
        raise UpstreamChoiceError(f"upstream error in the response: {str(choice.get('error'))[:200]}")
    if finish not in {"stop", "tool_calls"}:
        # An output cutoff can contain no text or incomplete tool JSON.
        # Preserve earlier edits, but never execute a partial tool call
        # or turn an exhausted response into successful completion.
        raise (CutOff if finish == "length" else RuntimeError)(f"model response incomplete: finish_reason={str(finish)[:32]}")
    message = choice["message"]
    messages.append(message)
    calls = [
        {"id": c["id"], "name": c["function"]["name"], "arguments": c["function"]["arguments"]}
        for c in message.get("tool_calls") or []
    ]
    return calls, not calls


def responses_step(args, messages, tools, allow_tools, meter=None):
    """One Responses API step, stateless (store false): every output item, reasoning included,
    goes back as input on the next step. Some models accept function tools together with a
    reasoning effort only on this route. Returns (tool calls, finished)."""
    system = [m["content"] for m in messages if m.get("role") == "system"]
    body = {
        "model": args.model,
        "instructions": "\n\n".join(system),
        "input": [m for m in messages if m.get("role") != "system"],
        "max_output_tokens": args.max_output_tokens,
        "store": False,
        "include": ["reasoning.encrypted_content"],
    }
    if allow_tools:
        body["tools"] = [{"type": "function", **t["function"]} for t in tools]
        body["parallel_tool_calls"] = bool(getattr(args, "parallel", False))
    if args.reasoning_effort:
        body["reasoning"] = {"effort": args.reasoning_effort}
    reply = request("/v1/responses", body)
    if meter is not None:
        meter.add(reply)
    if reply.get("status") != "completed":
        raise (CutOff if reply.get("status") == "incomplete" else RuntimeError)(f"model response incomplete: status={str(reply.get('status'))[:32]}")
    output = reply.get("output") or []
    messages.extend(output)
    calls = [
        {"id": item["call_id"], "name": item["name"], "arguments": item["arguments"]}
        for item in output
        if item.get("type") == "function_call"
    ]
    return calls, not calls


def combine(me, agents, work, base, source, cache, root=Path("/work/combined")):
    """Publish this agent's current diff, fetch the other agents' latest shared drafts, and merge
    everything in agent order the way the grader's combining step does. The merged tree stays in
    `root` for the agent to test. `cache` maps agent -> (rev, text) so unchanged drafts are not re-read."""
    git = ["git", "-c", "user.name=CooperBench", "-c", "user.email=benchmark@localhost"]
    stage(work)
    mine = subprocess.check_output(["git", "diff", "--cached", "--binary", base], cwd=work, timeout=30).decode("utf-8")
    for index, chunk in enumerate(list(patch_chunks(mine)) or [""]):
        action({"a": "share", "index": index, "text": chunk})
        time.sleep(0.06)
    shared = request("/world/view")["shared"]
    patches = {me: mine}
    handed = {agent: bool(shared[agent].get("handedIn")) for agent in agents}
    for agent in agents:
        if agent == me or not shared[agent]["rev"]:
            continue
        if cache.get(agent, (0, ""))[0] != shared[agent]["rev"]:
            parts = []
            for index in range(shared[agent]["chunks"]):
                reply = request("/world/act", {"a": "peek", "agent": agent, "index": index})
                if reply.get("ok") is not True:  # the draft was replaced while reading; use what was read
                    break
                parts.append(reply["text"])
                time.sleep(0.06)
            cache[agent] = (shared[agent]["rev"], "".join(parts))
        patches[agent] = cache[agent][1]
    saved = root.parent / "shared"  # each agent's shared changes as a file, for an agent that integrates by hand
    saved.mkdir(exist_ok=True)
    for agent, text in patches.items():
        if agent != me:
            (saved / f"{agent}.patch").write_text(text)
    if root.exists():
        shutil.rmtree(root)
    (source if callable(source) else lambda r: copy_baseline(Path(source), r))(root)  # a task set lays out its own start
    run = lambda *a, **k: subprocess.run([*git, *a], cwd=root, capture_output=True, text=True, timeout=60, **k)  # noqa: E731
    run("init", "-q")
    run("add", "--all")
    run("commit", "-qm", "base")
    run("branch", "-M", "main")
    start = run("rev-parse", "HEAD").stdout.strip()
    report = {}
    for agent in agents:
        text = patches.get(agent)
        if text is None:
            report[agent] = {"status": "has not shared any work yet"}
            continue
        if not text.strip():
            report[agent] = {"status": "no changes yet"}
            continue
        run("checkout", "-q", "-b", agent, start)
        if run("apply", "--index", "--binary", "-", input=text).returncode:
            report[agent] = {"status": "its changes do not apply to the original code"}
            run("checkout", "-q", "-f", "main")
            run("reset", "-q", "--hard")
            continue
        run("commit", "-qm", agent)
        run("checkout", "-q", "main")
        if run("merge", "--no-edit", "-q", agent).returncode:
            files = run("diff", "--name-only", "--diff-filter=U").stdout.split()
            excerpt = run("diff").stdout[:1500]
            run("merge", "--abort")
            report[agent] = {"status": "CONFLICT: left out of the combined code", "files": files, "conflict": excerpt}
        else:
            report[agent] = {"status": "merged"}
    for agent in agents:
        report[agent]["handed_in"] = handed[agent]
    return {"you": me, "shared_patches": str(saved), "combined_code": str(root), "merge_order": agents, "agents": report,
            "note": "Work is merged in agent order; work that conflicts with what is already merged is left out, "
                    "exactly as the final combining step will do. Run the tests in the combined code to see whether the features work together."}


def share_final(work, base):
    """Publish the finished diff so an agent that hands in is visible to the others in its final form."""
    stage(work)
    mine = subprocess.check_output(["git", "diff", "--cached", "--binary", base], cwd=work, timeout=30).decode("utf-8")
    for index, chunk in enumerate(list(patch_chunks(mine)) or [""]):
        action({"a": "share", "index": index, "text": chunk})
        time.sleep(0.06)


def wait_for_team(me, agents, limit=240):
    """Block until every other agent has handed in, or `limit` seconds pass. One tool action."""
    end = time.monotonic() + limit
    while True:
        shared = request("/world/view")["shared"]
        waiting = [a for a in agents if a != me and not shared[a].get("handedIn")]
        if not waiting or time.monotonic() >= end:
            return {"all_handed_in": not waiting, "still_working": waiting,
                    "has_shared_work": [a for a in agents if a != me and shared[a]["rev"]]}
        time.sleep(5)


# ---- Keep-going loop and the record of result against tokens and time -------------------------
#
# An agent stops when it says it is finished, usually long before any budget is spent. With
# --keep-tokens and/or --keep-seconds the session does not end there: the agent is told, in
# general words, that budget remains, and the loop continues until the budget is spent. The
# three texts below are the exact words used; nothing else is added. {left} is the share of
# the budget that remains ("about 60%").
#
# Every time the agent says it is finished, when a --marks token count is crossed and at the
# end, the workspace diff is recorded with the tokens and seconds at that moment, so each
# point can be graded afterwards (native/snapshots.py). One run to four times a budget also
# gives the points at one and two times.

KEEP_GOING_TEXT = (
    "You said the work is finished. The session is not over: {left} of the budget for this work remains, "
    "and it is yours to use. The goal has not changed: every requirement you were given should hold when it "
    "is checked independently. Keep working toward that in whatever way you judge best, and say again when "
    "you are finished."
)
# --fresh: every continuation starts a new conversation. The workspace and one notes file carry over.
NOTES_FILE = "/work/NOTES.md"
FRESH_FIRST_TEXT = (
    "This work may continue over several sessions. A later session starts with no memory of this one: it "
    f"gets the workspace as you leave it and the file {NOTES_FILE}, nothing else. Write in that file whatever "
    "the next session should know."
)
FRESH_NEXT_TEXT = (
    "This is a continuation. An earlier session of yours worked on this and said it was finished. You have no "
    f"memory of it: its work is in the workspace as it left it, and its notes for you are in {NOTES_FILE}. "
    "{left} of the budget for this work remains, and it is yours to use. The goal has not changed: every "
    "requirement you were given should hold when it is checked independently. Keep working toward that in "
    f"whatever way you judge best, keep {NOTES_FILE} up to date for the session after you, and say when you "
    "are finished."
)
CUT_OFF_TEXT = "Your last response was cut off at the output limit and was discarded. Continue in smaller steps."
DROPPED_OUTPUT = "[output removed to save space]"
DROPPED_STEPS = ("[Earlier steps of this session were removed to save space. The workspace holds all work "
                 "done so far.]")
SNAPSHOT_MAGIC = "SNAP1 "


def usage_of(reply):
    """(input, output, cached) tokens of one model reply, Responses or Chat Completions."""
    u = reply.get("usage") or {}
    if "input_tokens" in u or "output_tokens" in u:
        cached = (u.get("input_tokens_details") or {}).get("cached_tokens", 0)
        return int(u.get("input_tokens", 0)), int(u.get("output_tokens", 0)), int(cached or 0)
    cached = (u.get("prompt_tokens_details") or {}).get("cached_tokens", 0)
    return int(u.get("prompt_tokens", 0)), int(u.get("completion_tokens", 0)), int(cached or 0)


def _ours(item):
    """True for an item the client added (tool result or user text), false for model output."""
    return item.get("type") == "function_call_output" or item.get("role") in ("tool", "user")


def _output_key(item):
    if item.get("type") == "function_call_output":
        return "output"
    if item.get("role") == "tool":
        return "content"
    return None


def compact(messages, free_chars, keep_recent=6):
    """Shrink a conversation in place by about `free_chars` characters. Returns what was done.

    First the oldest tool outputs are replaced by a one-line marker (never the `keep_recent` latest).
    If that is not enough, the oldest whole steps after the task text are removed and one line says
    so. The system text and the task text (the first two items) are never touched, and a tool call
    is never separated from its result. Works on both message formats."""
    freed, stubbed, dropped = 0, 0, 0
    outputs = [i for i, m in enumerate(messages) if i >= 2 and _output_key(m)]
    for i in outputs[: max(0, len(outputs) - keep_recent)]:
        if freed >= free_chars:
            break
        key = _output_key(messages[i])
        if messages[i][key] == DROPPED_OUTPUT:
            continue
        freed += len(messages[i][key]) - len(DROPPED_OUTPUT)
        messages[i][key] = DROPPED_OUTPUT
        stubbed += 1
    if freed < free_chars:
        # a step starts where model output follows something the client added
        starts = [i for i in range(3, len(messages)) if _ours(messages[i - 1]) and not _ours(messages[i])]
        cut = 2
        for i in starts[: max(0, len(starts) - 1)]:  # keep at least the last two steps
            cut = i
            if freed + sum(len(wire(m)) for m in messages[2:i]) >= free_chars:
                break
        if cut > 2:
            freed += sum(len(wire(m)) for m in messages[2:cut])
            dropped = cut - 2
            messages[2:cut] = [{"role": "user", "content": DROPPED_STEPS}]
    return {"freed_chars": freed, "outputs_stubbed": stubbed, "items_dropped": dropped}


def workspace_patch(work, base, timeout=120):
    stage(work, timeout)
    return subprocess.check_output(["git", "diff", "--cached", "--binary", base], cwd=work, timeout=timeout).decode("utf-8")


def snapshot_drafts(header, patch, chunk_chars, max_chunks, max_bytes=1 << 30):
    """The world actions' texts for one snapshot: one or more drafts, each a header line then base64 of the
    zlib-compressed diff. A diff equal to the previous snapshot's is sent as a header alone (`same_as`)."""
    if header.get("same_as") is not None:
        return [[SNAPSHOT_MAGIC + json.dumps({**header, "part": 1, "parts": 1}, separators=(",", ":"))]]
    data = base64.b64encode(zlib.compress(patch.encode(), 9)).decode()
    per = max(chunk_chars, min(chunk_chars * (max_chunks - 1), max_bytes - 1024))  # 1024: room for the header line
    pieces = [data[i:i + per] for i in range(0, len(data), per)] or [""]
    drafts = []
    for n, piece in enumerate(pieces, 1):
        head = SNAPSHOT_MAGIC + json.dumps({**header, "part": n, "parts": len(pieces)}, separators=(",", ":"))
        drafts.append([head] + [piece[i:i + chunk_chars] for i in range(0, len(piece), chunk_chars)])
    return drafts


CHECK_MAGIC = "CHECK1 "
CHECK_ROOT = Path("/opt/cooperbench")  # where the image keeps each task's baseline and check.json
# Files a test run leaves behind; never part of a recorded diff when snapshots are on.
SCRATCH = [".pytest_cache/", "__pycache__/", "*.pyc", ".hypothesis/", ".ruff_cache/", ".mypy_cache/", "*.egg-info/",
           ".coverage", ".numba_cache/"]


def junit_results(path):
    """test id -> passed, from a JUnit XML file as pytest writes it. A missing or broken file is no results."""
    import xml.etree.ElementTree as ET
    out = {}
    try:
        for case in ET.parse(path).iter("testcase"):
            bad = any(child.tag in ("failure", "error", "skipped") for child in case)
            out[f"{case.get('classname', '')}::{case.get('name', '')}"] = not bad
    except (OSError, ET.ParseError):
        pass
    return out


def run_check(name, tree, scratch, root=None):
    """Run a task's own check on a clean copy of the recorded work and return its result, or None when the
    task ships no check. `tree` is that task's directory inside an export of the recorded diff.

    The check is `tasks/NAME/check.json` in the image, read-only for the agent: {"restore": [paths taken
    again from the baseline, so edited tests do not count], "command": shell text run in the copy with the
    task's environment; `$JUNIT` is where it should write JUnit XML, "timeout": seconds,
    "reference": optional file of test ids, one per line, that count}. The result is the share of the
    reference ids (or of all ids run) that pass."""
    task = (root or CHECK_ROOT) / "tasks" / name
    try:
        spec = json.loads((task / "check.json").read_text())
    except OSError:
        return None
    for rel in spec.get("restore", []):
        src, dst = task / "repo" / rel, tree / rel
        if dst.is_dir():
            shutil.rmtree(dst)
        elif dst.exists():
            dst.unlink()
        if src.is_dir():
            copy_baseline(src, dst)
        elif src.is_file():
            dst.parent.mkdir(parents=True, exist_ok=True)
            dst.write_bytes(src.read_bytes())
    junit = scratch / f"{name}.xml"
    junit.unlink(missing_ok=True)
    began = time.monotonic()
    saved = dict(TASK_ENV)
    TASK_ENV.update(COOPERBENCH_TASK=name, JUNIT=str(junit))
    try:
        ran = shell(spec["command"], tree, timeout=spec.get("timeout", 900), output_cap=2000)
    finally:
        TASK_ENV.clear()
        TASK_ENV.update(saved)
    results = junit_results(junit)
    try:
        reference = [line for line in (task / spec["reference"]).read_text().splitlines() if line]
    except (KeyError, OSError):
        reference = sorted(results)
    files = {}
    for test in reference:
        row = files.setdefault(test.split("::")[0], [0, 0])
        row[0] += bool(results.get(test))
        row[1] += 1
    return {"passed": sum(bool(results.get(t)) for t in reference), "total": len(reference), "ran": len(results),
            "seconds": round(time.monotonic() - began, 1), "exit_code": ran["exit_code"], "timed_out": ran["timed_out"],
            "tail": ran["output"][-600:], "by_file": files}


class Meter:
    """Tokens, time and snapshots of one coding session."""

    def __init__(self, args, work, base):
        self.work, self.base = work, base
        self.keep_tokens = getattr(args, "keep_tokens", 0) or 0
        self.keep_seconds = getattr(args, "keep_seconds", 0) or 0
        self.marks = sorted(int(m) for m in (getattr(args, "marks", "") or "").split(",") if m)
        self.keep = bool(self.keep_tokens or self.keep_seconds)
        self.every = getattr(args, "snapshot_seconds", 0) or 0  # also record the workspace every this many seconds
        self.next_time = self.every
        self.record = self.keep or bool(self.marks) or bool(self.every) or bool(getattr(args, "snapshots", False))
        self.started = time.monotonic()
        self.input = self.output = self.cached = self.calls = self.commands = 0
        self.last_input = 0
        self.count, self.last_sha, self.last_k, self.stops = 0, None, None, 0
        self.check = bool(getattr(args, "check", False))  # run each task's own check at every snapshot
        self.names = getattr(args, "check_names", None) or []  # [(task, directory inside the workspace or "")]
        self.paused, self.checked = 0.0, {}
        if self.record:
            info = work / ".git/info"
            info.mkdir(exist_ok=True)
            with (info / "exclude").open("a") as out:
                out.write("\n".join(SCRATCH) + "\n")

    def add(self, reply):
        i, o, c = usage_of(reply)
        self.input, self.output, self.cached, self.calls = self.input + i, self.output + o, self.cached + c, self.calls + 1
        self.last_input = i

    @property
    def tokens(self):
        return self.input + self.output

    def seconds(self):
        return time.monotonic() - self.started - self.paused  # time spent recording and checking is not the agent's

    def checks(self, k):
        """Each task's check on an export of the diff just recorded; unchanged tasks reuse their last result."""
        scratch = self.work.parent / ".check"
        out = {}
        for name, sub in self.names:
            tree_id = subprocess.check_output(["git", "write-tree"] + ([f"--prefix={sub}/"] if sub else []),
                                              cwd=self.work, text=True, timeout=120).strip()
            if self.checked.get(name, (None, None))[0] != tree_id:
                shutil.rmtree(scratch, ignore_errors=True)
                (scratch / "tree").mkdir(parents=True)
                subprocess.run(["git", "checkout-index", "-a", f"--prefix={scratch}/tree/"], cwd=self.work, check=True, timeout=300)
                result = run_check(name, scratch / "tree" / sub if sub else scratch / "tree", scratch)
                shutil.rmtree(scratch, ignore_errors=True)
                if result is None:
                    continue
                self.checked[name] = (tree_id, result)
            out[name] = self.checked[name][1]
        if out:
            data = base64.b64encode(zlib.compress(json.dumps(out, separators=(",", ":")).encode(), 9)).decode()
            head = CHECK_MAGIC + json.dumps({"k": k}, separators=(",", ":"))
            for index, text in enumerate([head] + [data[i:i + 1900] for i in range(0, len(data), 1900)]):
                action({"a": "share", "index": index, "text": text})
                time.sleep(0.06)

    def spent(self):
        return bool((self.keep_tokens and self.tokens >= self.keep_tokens)
                    or (self.keep_seconds and self.seconds() >= self.keep_seconds))

    def left(self):
        shares = []
        if self.keep_tokens:
            shares.append(1 - self.tokens / self.keep_tokens)
        if self.keep_seconds:
            shares.append(1 - self.seconds() / self.keep_seconds)
        return f"about {max(1, round(100 * min(shares)))}%"

    def crossed(self):
        """The marks passed since the last call, removed from the list."""
        done = [m for m in self.marks if self.tokens >= m]
        self.marks = [m for m in self.marks if self.tokens < m]
        return done

    def due(self):
        """True once per --snapshot-seconds interval that has passed (checked between model steps)."""
        if not self.every or self.seconds() < self.next_time:
            return False
        self.next_time = (int(self.seconds() // self.every) + 1) * self.every
        return True

    def snapshot(self, reason, mark=None):
        """Record the workspace diff with the tokens and seconds now. Never ends the session on failure."""
        if not self.record:
            return
        began = time.monotonic()
        try:
            patch = workspace_patch(self.work, self.base)
            sha = hashlib.sha256(patch.encode()).hexdigest()
            self.count += 1
            header = {"k": self.count, "reason": reason, "tokens": self.tokens, "input_tokens": self.input,
                      "output_tokens": self.output, "cached_tokens": self.cached, "seconds": round(self.seconds(), 1),
                      "calls": self.calls, "commands": self.commands, "stops": self.stops,
                      "bytes": len(patch.encode()), "sha256": sha}
            if mark is not None:
                header["mark"] = mark
            if sha == self.last_sha:
                header["same_as"] = self.last_k
            limits = request("/world/view")["submissionLimits"]
            chunk = min(int(limits["chunkBytes"]), 1900)
            for draft in snapshot_drafts(header, patch, chunk, int(limits["maxChunks"]), int(limits["maxPatchBytes"])):
                for index, text in enumerate(draft):
                    action({"a": "share", "index": index, "text": text})
                    time.sleep(0.06)
            if sha != self.last_sha:
                self.last_sha, self.last_k = sha, self.count
            if self.check:
                self.checks(self.count)
        except Exception as error:  # the record is evidence about the run, not part of the agent's work
            print(json.dumps({"snapshot_error": f"{type(error).__name__}: {error}"[:300], "reason": reason}), file=sys.stderr, flush=True)
        finally:
            self.paused += time.monotonic() - began


def transient(error):
    """A model-call failure worth one more try: a timeout, a dropped connection or a 5xx. Never a refusal
    for credit, authentication or a bad request."""
    if isinstance(error, urllib.error.HTTPError):
        return error.code in (500, 502, 503, 504)
    return isinstance(error, (urllib.error.URLError, TimeoutError, ConnectionError))


class UpstreamChoiceError(ConnectionError):
    """A 200 reply whose choice carries the upstream provider's failure (finish_reason "error")."""


class CutOff(RuntimeError):
    """The model's response hit the output limit."""


# ---- A team with every file handed out before coding starts --------------------------------------
#
# --team N (N agents in one project, native/cb.py cell key team=N). The order is Co-Coder's
# (arXiv:2606.00953): an interface plan, a dependency graph from it, a partition of the files with few
# dependencies between agents. Agent 1 writes the plan as skeleton files while the others wait. The plan
# travels through the world's draft record as a snapshot with reason "plan". Every client then computes
# the same owner for every file from the plan's bytes (owners(), no model call), and each agent implements
# its own files. There is no manager and no agent that merges: the combined project is, for every file,
# its owner's version (native/cpe_team.py). The texts below are the exact words the agents get.

PLAN_TEXT = (
    "You are agent-1 of a team of {n} agents that will write this project together. Before anyone writes code, "
    "you alone write the interface plan, and the other agents wait for it. The plan is the project as skeleton "
    "files: create every source file the project needs, each with its imports, its constants, and every class, "
    "method and function with the full signature and a docstring that says what it does precisely enough for "
    "another agent to call it without seeing the body. Leave the bodies unwritten (`raise NotImplementedError`). "
    "The skeleton should import without errors. Say you are finished as soon as the plan is complete: the files "
    "are then divided among the {n} of you automatically, and you get your share to implement."
)
TEAM_TEXT = (
    "You are {agent}, one of {n} agents writing this project together. The interface plan is in the workspace: "
    "the source files exist as skeletons with signatures and docstrings, written by agent-1. Every file has one "
    "owner.\n\nYour files:\n{mine}\n\nThe other agents' files:\n{theirs}\n\n"
    "Implement your files completely. The combined project takes each file from its owner and from nobody "
    "else, so your changes to another agent's file are discarded. The other agents rely on the signatures in "
    "the plan; if one has to change, tell them with send_message. A file in nobody's list belongs to the "
    "lowest-numbered agent that creates it. The sync_team tool copies the other agents' current versions of "
    "their files into your workspace, so you can run the tests against their real code and not the skeleton. "
    "The combined project is checked independently against the requirements."
)
PLAN_ACK = "ACK1"


def source_files(tree, start=None):
    """Path -> text of the plan's Python source files: every .py file outside the visible tests and examples that
    the starting workspace `start` does not already hold (the benchmark ships some .py files as data; nobody
    writes those, so nobody owns them)."""
    out = {}
    for path in sorted(Path(tree).rglob("*.py")):
        rel = path.relative_to(tree).as_posix()
        if rel.split("/")[0] in ("check_tests", "unit_tests", "tests", "examples", "docs", ".git") or "__pycache__" in rel:
            continue
        if start is not None and (Path(start) / rel).exists():
            continue
        out[rel] = path.read_text(errors="replace")
    return out


def import_edges(files):
    """Undirected dependencies between the files, read from their import lines with no parser, so every
    Python version and the controller read the same graph."""
    modules = {}
    for rel in files:
        dotted = rel[:-3].replace("/", ".")
        modules[dotted] = rel
        if dotted.endswith(".__init__"):
            modules[dotted[:-9]] = rel
    edges = set()
    for rel, text in files.items():
        package = rel.split("/")[:-1]
        for line in text.splitlines():
            found = re.match(r"\s*from\s+(\.*)([\w.]*)\s+import\s+(.+)", line)
            names = []
            if found:
                dots, module, what = found[1], found[2], found[3]
                base = ".".join(package[: len(package) - (len(dots) - 1)] if dots else [])
                stem = ".".join(x for x in (base, module) if x) if dots else module
                names = [stem] + [f"{stem}.{w.strip().split(' ')[0]}" for w in what.strip("() \\").split(",") if w.strip()]
            else:
                found = re.match(r"\s*import\s+(.+)", line)
                if found:
                    names = [w.strip().split(" ")[0] for w in found[1].split(",")]
            for name in names:
                target = modules.get(name)
                if target and target != rel:
                    edges.add((min(rel, target), max(rel, target)))
    return sorted(edges)


def owners(files, n):
    """file -> agent number (1..n). Groups of similar size with few dependencies between groups: the largest
    files are dealt to the lightest group, then single files move while that lowers the number of cut
    dependencies and keeps every group within a quarter of the mean size plus the largest file. A file's size
    is its number of functions and methods plus one. Deterministic: no randomness, ties by path."""
    weight = {f: 1 + len(re.findall(r"(?m)^\s*(?:async\s+)?def\s", text)) for f, text in files.items()}
    edges = import_edges(files)
    near = {f: set() for f in files}
    for a, b in edges:
        near[a].add(b)
        near[b].add(a)
    group, load = {}, [0] * n
    for f in sorted(files, key=lambda f: (-weight[f], f)):
        cut = [sum(1 for g in near[f] if g in group and group[g] != k) for k in range(n)]
        k = min(range(n), key=lambda k: (load[k] > min(load), cut[k], load[k], k))  # the lightest group; ties by fewer cuts
        group[f] = k
        load[k] += weight[f]
    limit = 1.25 * sum(weight.values()) / n + max(weight.values(), default=0)
    floor = 0.5 * sum(weight.values()) / n
    for _ in range(10 * len(files)):
        best = None
        for f in sorted(files):
            here = group[f]
            inside = sum(1 for g in near[f] if group[g] == here)
            for k in range(n):
                if k == here or load[k] + weight[f] > limit or load[here] - weight[f] < floor:
                    continue
                gain = sum(1 for g in near[f] if group[g] == k) - inside
                if gain > 0 and (best is None or gain > best[0]):
                    best = (gain, f, k)
        if best is None:
            break
        _, f, k = best
        load[group[f]] -= weight[f]
        load[k] += weight[f]
        group[f] = k
    return {f: group[f] + 1 for f in sorted(files)}


def read_draft(agent):
    """(header, text) of an agent's current draft when it is a one-part snapshot, else (None, None)."""
    shared = request("/world/view")["shared"][agent]
    if not shared["rev"] or not shared["chunks"]:
        return None, None
    parts = []
    for index in range(shared["chunks"]):
        reply = request("/world/act", {"a": "peek", "agent": agent, "index": index})
        if reply.get("ok") is not True:  # replaced while reading
            return None, None
        parts.append(reply["text"])
        time.sleep(0.06)
    if not parts[0].startswith(SNAPSHOT_MAGIC):
        return None, None
    header = json.loads(parts[0][len(SNAPSHOT_MAGIC):])
    if header.get("same_as") is not None:
        return header, None
    if header.get("parts") != 1:
        return None, None
    try:  # a draft read while its owner is still writing it is incomplete: not readable now, read again later
        text = zlib.decompress(base64.b64decode("".join(parts[1:]))).decode()
    except (ValueError, zlib.error):
        return None, None
    return (header, text) if hashlib.sha256(text.encode()).hexdigest() == header["sha256"] else (None, None)


def tree_of(source, patch, root):
    """The starting workspace with one diff applied, in a scratch directory (no code runs)."""
    if root.exists():
        shutil.rmtree(root)
    copy_baseline(Path(source), root)
    subprocess.run(["git", "init", "-q"], cwd=root, check=True, timeout=30)
    done = subprocess.run(["git", "apply", "--binary", "--whitespace=nowarn", "-"], cwd=root, input=patch.encode(),
                          capture_output=True, timeout=60)
    shutil.rmtree(root / ".git", ignore_errors=True)
    return done.returncode == 0


class Team:
    def __init__(self, args, source, work, peers):
        self.n, self.me, self.source, self.work = args.team, args.agent, Path(source), work
        self.index = int(self.me.rsplit("-", 1)[1])
        self.peers = sorted(peers, key=lambda a: int(a.rsplit("-", 1)[1]))
        self.own, self.planning, self.seen = {}, self.index == 1, {}
        self.plan_limit = getattr(args, "plan_seconds", 0) or 900

    def assignment(self):
        mine = [f for f, k in self.own.items() if k == self.index]
        theirs = "\n".join(f"agent-{k}: " + ", ".join(f for f, o in self.own.items() if o == k)
                           for k in range(1, self.n + 1) if k != self.index)
        return TEAM_TEXT.format(agent=self.me, n=self.n, mine="\n".join(mine) or "(none)", theirs=theirs)

    def publish_plan(self, meter):
        """Agent 1: record the plan, wait until the others have fetched it, compute the owners."""
        meter.snapshot("plan")
        end = time.monotonic() + 300
        while time.monotonic() < end:
            shared = request("/world/view")["shared"]
            if all(shared[a]["rev"] for a in self.peers):
                break
            time.sleep(3)
        self.own = owners(source_files(self.work, self.source), self.n)
        self.planning = False

    def wait_for_plan(self, limit):
        """Another agent: block until agent 1 has recorded the plan, put it in the workspace, acknowledge."""
        end = time.monotonic() + limit
        while True:
            header, text = read_draft("agent-1")
            if header and header.get("reason") == "plan" and text is not None:
                break
            if time.monotonic() >= end:
                raise RuntimeError("no interface plan arrived from agent-1")
            time.sleep(5)
        if text.strip():
            subprocess.run(["git", "apply", "--binary", "--whitespace=nowarn", "-"], cwd=self.work, input=text.encode(),
                           check=True, timeout=60)
        action({"a": "share", "index": 0, "text": PLAN_ACK})
        self.own = owners(source_files(self.work, self.source), self.n)

    def sync(self):
        """Copy the other agents' current versions of their files into this workspace."""
        report = {}
        for agent in self.peers:
            k = int(agent.rsplit("-", 1)[1])
            try:
                header, text = read_draft(agent)
                if header is None or header.get("reason") == "plan":
                    report[agent] = "nothing recorded yet"
                    continue
                if text is None:  # unchanged since an earlier recording
                    report[agent] = "unchanged" if self.seen.get(agent) == header.get("same_as") else "not readable right now"
                    continue
                scratch = self.work.parent / "peer"
                if not tree_of(self.source, text, scratch):
                    report[agent] = "its recorded work does not apply"
                    continue
                copied = []
                for path in sorted(scratch.rglob("*")):
                    rel = path.relative_to(scratch).as_posix()
                    if not path.is_file() or "__pycache__" in rel:
                        continue
                    owner = self.own.get(rel)
                    unowned_new = owner is None and not (self.source / rel).exists() and not (self.work / rel).exists()
                    if owner == k or unowned_new:
                        target = self.work / rel
                        if not target.exists() or target.read_bytes() != path.read_bytes():
                            target.parent.mkdir(parents=True, exist_ok=True)
                            target.write_bytes(path.read_bytes())
                            copied.append(rel)
                self.seen[agent] = header["k"]
                report[agent] = {"updated_files": copied}
            except Exception as error:
                report[agent] = f"{type(error).__name__}: {error}"[:200]
        return {"agents": report, "note": "The others' work is recorded every few minutes and whenever they say they are finished."}



def coding(args, task, work=Path("/work/repo"), source=None):
    source = Path(source or task.get("source") or "/opt/cooperbench/repo")
    peers = task.get("peers") or ([task["peer"]] if task.get("peer") else [])
    if work.exists():
        raise RuntimeError("coding workspace already exists; exactly one episode is required")
    if task.get("prebuilt"):  # render_jobs already assembled the projects side by side
        os.rename(source, work)
    elif task.get("setup"):  # another task set lays out its own starting state (pb_guest.py)
        task["setup"](work)
    else:
        copy_baseline(source, work)
    for command in (
        ["git", "init", "-q"],
        ["git", "add", "--all"],
        [
            "git",
            "-c",
            "user.name=CooperBench",
            "-c",
            "user.email=benchmark@localhost",
            "commit",
            "-qm",
            "benchmark base",
        ],
    ):
        subprocess.run(command, cwd=work, check=True, timeout=30)
    base = subprocess.check_output(["git", "rev-parse", "HEAD"], cwd=work, text=True).strip()
    exclude = source.parent / "exclude"  # a task may name by-products of its test command that are never handed in
    if exclude.is_file() and not task.get("prebuilt"):
        (work / ".git/info").mkdir(exist_ok=True)
        (work / ".git/info/exclude").write_text(exclude.read_text())
    if task.get("after_base"):
        task["after_base"](work)
    messages = [
        {
            "role": "system",
            "content": task.get("system") or (
                "Implement the assigned feature in /work/repo. Use local shell and file operations only. "
                "Existing repository tests are available; hidden evaluation tests are not. "
                "Use python3 or the patch command to edit files. The apply_patch, applypatch and ed commands are unavailable. "
                "Keep changes focused on the assigned features. "
                "The final patch must implement the requirements. Do not change the benchmark client or submission tools. "
                f"You have at most {args.max_actions} tool actions. End with a plain-text response when finished. "
                "If send_message is listed among the tools, use it to coordinate compatible changes "
                "with the other agent; messages arrive before your next model step. "
                "If that tool is absent, no inter-agent communication is available."
            ),
        },
        {"role": "user", "content": task["description"]},
    ]
    tools = [
        {
            "type": "function",
            "function": {
                "name": "bash",
                # --parallel: the model may return several bash calls in one turn. They run one after another in the
                # order given, each with its own output, and each counts toward the action limit.
                "description": "Run a local shell command in /work/repo."
                + (" You may send several independent commands at once; they run in the order given and each "
                   "returns its own output." if getattr(args, "parallel", False) else ""),
                "parameters": {
                    "type": "object",
                    "properties": {"command": {"type": "string"}},
                    "required": ["command"],
                    "additionalProperties": False,
                },
            },
        }
    ]
    if task["communication"]:
        tools.append(
            {
                "type": "function",
                "function": {
                    "name": "send_message",
                    "description": "Send text to the other agent."
                    if len(peers) < 2
                    else "Send text to every other agent.",
                    "parameters": {
                        "type": "object",
                        "properties": {"text": {"type": "string"}},
                        "required": ["text"],
                        "additionalProperties": False,
                    },
                },
            }
        )
    sharing, drafts = bool(getattr(args, "sharing", False)) and bool(peers), {}
    if sharing:
        everyone = sorted([args.agent, *peers], key=lambda a: int(a.rsplit("-", 1)[1]))
        if getattr(args, "integrator", False):  # the integrator's copy is the product, not a branch to merge
            everyone = everyone[:-1]
        tools.append(
            {
                "type": "function",
                "function": {
                    "name": "check_combined",
                    "description": "Try the final combining step now. Shares your current changes with the other agents, "
                    "fetches the changes they have shared, and merges everyone's work in agent order. Returns, for each "
                    "agent, whether its work merged or conflicted, with the conflicting files. The merged code is left "
                    "in /work/combined so you can run tests on it, and each agent's changes are saved as "
                    "/work/shared/agent-N.patch. Only /work/repo is handed in as your work.",
                    "parameters": {"type": "object", "properties": {}, "required": [], "additionalProperties": False},
                },
            }
        )
        if task.get("integrator"):
            tools.append(
                {
                    "type": "function",
                    "function": {
                        "name": "wait_for_team",
                        "description": "Wait up to four minutes for the other agents to hand in their finished work. "
                        "Returns who is still working and who has shared work so far.",
                        "parameters": {"type": "object", "properties": {}, "required": [], "additionalProperties": False},
                    },
                }
            )
    team = Team(args, source, work, peers) if getattr(args, "team", 0) else None
    if team:
        tools.append(
            {
                "type": "function",
                "function": {
                    "name": "sync_team",
                    "description": "Copy the other agents' current versions of their own files into /work/repo.",
                    "parameters": {"type": "object", "properties": {}, "required": [], "additionalProperties": False},
                },
            }
        )
    used, last_message = 0, 0
    responses = getattr(args, "api", "chat") == "responses"
    # A deadline counts from here. No model step and no tool action starts after it; whatever is in the
    # workspace then is handed in. One shell command already running may finish (at most its 30 s limit).
    deadline = getattr(args, "deadline", 0) or 0
    late = (lambda: time.monotonic() >= started + deadline) if deadline else (lambda: False)
    started = time.monotonic()
    if deadline:
        messages[0]["content"] += (
            f" You have a deadline: {deadline} seconds from now. Whatever is in /work/repo at the deadline is "
            "handed in as it stands, so keep the code working as you go."
        )
    args.check_names = task.get("names") or [(os.environ.get("COOPERBENCH_TASK") or TASK_ENV.get("COOPERBENCH_TASK", ""), "")]
    meter = Meter(args, work, base)
    if SHELL_TIMEOUT != 30:
        messages[0]["content"] += f" One shell command may run for at most {SHELL_TIMEOUT} seconds."
    if team and team.planning:
        messages[1]["content"] = task["description"].rstrip("\n") + "\n\n" + PLAN_TEXT.format(n=team.n) + "\n"
    elif team:
        team.wait_for_plan(team.plan_limit + 600)
        messages[1]["content"] = task["description"].rstrip("\n") + "\n\n" + team.assignment() + "\n"
    fresh = bool(getattr(args, "fresh", False)) and meter.keep
    if fresh:
        messages[1]["content"] = messages[1]["content"].rstrip("\n") + "\n\n" + FRESH_FIRST_TEXT + "\n"
    opening = [dict(m) for m in messages]  # a fresh session starts again from these two
    context_limit = getattr(args, "context_tokens", 0) or 0
    steps, cut_offs, handover = 0, 0, None
    while meter.keep or steps < args.max_actions + 1:  # a kept-going session ends on its budget, not on a step count
        steps += 1
        if late() or meter.spent():
            break
        if context_limit and meter.last_input > context_limit:
            # about 4 characters per token; aim for 60% of the limit
            did = compact(messages, int((meter.last_input - 0.6 * context_limit) * 4))
            meter.last_input = 0
            print(json.dumps({"compacted": did, "tokens": meter.tokens}), file=sys.stderr, flush=True)
        if task["communication"]:
            inbox = request(f"/world/messages?since={last_message}")
            rows = inbox.get("messages", [])
            if rows:
                messages.append(
                    {
                        "role": "user",
                        "content": ("Messages from the other agent:\n" if len(peers) < 2 else "Messages from the other agents:\n")
                        + json.dumps(rows),
                    }
                )
                last_message = max(row["n"] for row in rows)
        try:
            for attempt in range(4 if meter.keep else 1):
                try:
                    calls, done = (responses_step if responses else chat_step)(
                        args, messages, tools, used < args.max_actions, meter
                    )
                    break
                except Exception as error:
                    if attempt == 3 or not meter.keep or not transient(error):
                        raise
                    time.sleep(5 * 3 ** attempt)
            cut_offs = 0
        except CutOff as provider_error:
            cut_offs += 1
            if meter.keep and cut_offs < 3:  # a long session survives a response that hit the output limit
                messages.append({"role": "user", "content": CUT_OFF_TEXT})
                continue
            try:
                seal_workspace(work, base)
            except Exception as submission_error:
                raise provider_error from submission_error
            raise
        except Exception as provider_error:
            # Preserve the actual work on a provider failure or spending refusal.
            # Re-raise so the lifecycle still records a failed episode; a sealed
            # patch never turns this into a successful execution.
            try:
                seal_workspace(work, base)
            except Exception as submission_error:
                raise provider_error from submission_error
            raise
        for mark in meter.crossed():
            meter.snapshot("mark", mark)
        if team and team.planning:
            # the plan is finished when agent 1 says so, or taken as it stands when the planning time is used up
            if done or meter.seconds() >= team.plan_limit:
                team.publish_plan(meter)
                if done:
                    messages.append({"role": "user", "content": team.assignment()})
                    continue
                handover = team.assignment()  # said after this step's tool results, which must follow their calls
        elif meter.due():
            meter.snapshot("time")
        if done:
            meter.stops += 1
            if not meter.keep:
                break
            meter.snapshot("finished")
            if late() or meter.spent():
                break
            if fresh:
                messages[:] = [dict(m) for m in opening]
                messages[1]["content"] = (task["description"].rstrip("\n") + "\n\n"
                                          + FRESH_NEXT_TEXT.replace("{left}", meter.left().capitalize()) + "\n")
                meter.last_input = 0
            else:
                messages.append({"role": "user", "content": KEEP_GOING_TEXT.replace("{left}", meter.left())})
            continue
        for call in calls:
            if late():
                result = {"error": "the deadline has passed; your work has been handed in as it stands"}
            elif used >= args.max_actions:
                result = {"error": "action budget exhausted"}
            else:
                used += 1
                meter.commands = used
                try:
                    arguments = json.loads(call["arguments"])
                except ValueError:
                    arguments = None
                if arguments is None or (call["name"] == "bash" and "\0" in str(arguments.get("command"))):
                    # a NUL byte in a command made Popen raise and ended the whole session (r1117-000427)
                    result = {"error": "the tool arguments are not valid: a command must be JSON text without NUL bytes"}
                elif call["name"] == "bash":
                    result = shell(arguments["command"], work)
                elif call["name"] == "send_message" and task["communication"]:
                    result = send_message(peers, arguments.get("text"))
                elif call["name"] == "sync_team" and team:
                    result = {"note": "The plan is not finished; there is nothing to copy yet."} if team.planning else team.sync()
                elif call["name"] == "check_combined" and sharing:
                    try:
                        result = combine(args.agent, everyone, work, base, task.get("setup") or source, drafts)
                    except Exception as error:
                        result = {"error": f"{type(error).__name__}: {error}"[:500]}
                elif call["name"] == "wait_for_team" and sharing and task.get("integrator"):
                    try:
                        result = wait_for_team(args.agent, everyone)
                    except Exception as error:
                        result = {"error": f"{type(error).__name__}: {error}"[:500]}
                else:
                    result = {"error": "unknown tool"}
            if responses:
                messages.append(
                    {"type": "function_call_output", "call_id": call["id"], "output": json.dumps(result)}
                )
            else:
                messages.append(
                    {"role": "tool", "tool_call_id": call["id"], "content": json.dumps(result)}
                )
        if handover:
            messages.append({"role": "user", "content": handover})
            handover = None
    if sharing:
        try:
            share_final(work, base)
        except Exception:  # sharing is a convenience for the team; the hand-in below is what counts
            pass
    meter.snapshot("end")
    print(json.dumps({"session": {"tokens": meter.tokens, "seconds": round(meter.seconds(), 1), "calls": meter.calls,
                                  "commands": meter.commands, "stops": meter.stops, "snapshots": meter.count}}),
          file=sys.stderr, flush=True)
    try:
        return seal_workspace(work, base)
    except ValueError as error:
        # Work larger than the world's hand-in limit is complete in the end snapshot, which has no size limit.
        if not meter.record or "submission limits" not in str(error):
            raise
        return submit(f"The work is larger than the hand-in limit. The end snapshot holds it: sha256 {meter.last_sha}.\n")


def transport_check(args, task):
    view = request("/world/view")
    assert view["you"] == args.agent
    assert not os.access("/etc/openswarm/cooperbench-assignments.json", os.R_OK)
    assert not Path("/opt/cooperbench/tests.patch").exists()
    for path in ("/world/events", "/world/state", "/world/final"):
        try:
            request(path)
        except urllib.error.HTTPError as error:
            assert error.code == 404
        else:
            raise AssertionError("observer data accessible to guest")
    if not task["communication"]:
        assert "messages" not in view
        for target in (task["peer"], "all", "public", "team"):
            result = request(
                "/world/act", {"a": "say", "to": target, "text": "disabled-channel probe"}
            )
            assert result["ok"] is False and "no channels" in result["error"]
    else:
        action({"a": "say", "to": task["peer"], "text": "enabled-channel probe"})
    reply = request(
        "/v1/chat/completions",
        {
            "model": args.model,
            "messages": [{"role": "user", "content": task["description"]}],
            "max_completion_tokens": 32,
        },
    )
    assert reply["choices"]
    patch = f"diff --git a/{args.agent}.txt b/{args.agent}.txt\nnew file mode 100644\n--- /dev/null\n+++ b/{args.agent}.txt\n@@ -0,0 +1 @@\n+transport fixture\n"
    return submit(patch)


def transport_interrupt():
    action({"a": "append", "index": 0, "text": "interrupted draft, never a submitted patch\n"})
    while True:
        time.sleep(1)


def load_task(agent, root=Path("/opt/cooperbench")):
    """This agent's assignment. Development guests get one private task.json from the
    trusted entrypoint. A native guest has no such entrypoint (swarm-init is the kernel's
    init), so its image carries both rows and the client selects its own by identity."""
    single = root / "task.json"
    if single.exists():
        return json.loads(single.read_text())
    match = re.search(r"agent-[1-9][0-9]*$", agent)
    if not match:
        raise RuntimeError(f"no assignment for agent identity {agent!r}")
    return json.loads((root / "assignments.json").read_text())[match.group(0)]


def render_task(agent, name, features, arm, root=Path("/opt/cooperbench"), extra="", integrator=False):
    """This agent's assignment for a task carried by the multi-task image, rendered at run time.

    `features` is the run's ordered feature list. Arm `solo`: one agent implements all of them.
    Arms `comm` and `no-comm`: agent-K implements the K-th feature. For two agents the text is
    byte-identical to prepare_assignments.py's conditional-v1 output; for more, only the phrases
    that count the agents change."""
    task = root / "tasks" / name
    if not re.fullmatch(r"[a-z0-9_]+-[0-9]+", name) or not task.is_dir():
        raise RuntimeError(f"no task environment {name!r} in this image")
    text = {f: (task / "features" / f"{f}.md").read_text() for f in features}
    match = re.search(r"agent-([1-9][0-9]*)$", agent)
    if not match or len(set(features)) != len(features) or not features:
        raise RuntimeError("an agent-N identity and distinct features are required")
    index, common = int(match[1]), {"source": str(task / "repo")}
    if arm == "solo":
        if index != 1:
            raise RuntimeError("the solo arm has exactly one agent")
        head = {1: "the following feature", 2: "both of the following features"}.get(
            len(features), "all of the following features"
        )
        body = f"Implement {head} in the same repository."
        body += "".join(f"\n\nFeature {f}:\n{text[f]}" for f in features)
        return {"description": body, "communication": False, "peer": None, "peers": [], **common}
    n = len(features)
    team = n + 1 if integrator else n  # the integrator is the highest-numbered agent and has no feature
    if integrator and index == team:
        others = [f"agent-{k}" for k in range(1, n + 1)]
        body = (
            f"You are agent-{index}, the integrator for a team of {n} other agents. Each of them is implementing one of "
            "the features below in its own private copy of the repository. You have no feature of your own.\n\n"
            "Your job is to produce the team's final product in /work/repo: one version of the code in which all of the "
            "features work together. Only your /work/repo is tested. The other agents' copies are not.\n\n"
            "How you get their work: the check_combined tool fetches what each agent has shared so far, saves each "
            "agent's changes as /work/shared/agent-N.patch, and builds a trial merge in /work/combined. The "
            "wait_for_team tool waits until the others have handed in. You can message them with send_message. "
            "How you run the integration is up to you.\n"
        )
        body += "".join(f"\n\nFeature {f} (agent-{k}):\n{text[f]}" for k, f in enumerate(features, 1))
        if extra:
            body += "\n\n" + extra.strip() + "\n"
        return {"description": body, "communication": arm == "comm", "peer": others[0], "peers": others,
                "integrator": True, **common}
    if index > len(features):
        raise RuntimeError(f"agent-{index} has no feature among {len(features)}")
    body = (root / "prompt-pair.txt").read_text()
    if n > 2:
        for old, new in (
            ("in parallel with another agent", f"in parallel with {n - 1} other agents"),
            ("2-way merging both branches", f"merging all {n} branches"),
            ("two developers", f"{n} developers"),
            ("so both agents can coordinate", "so all agents can coordinate"),
            ("the other agent reports", "another agent reports"),
            ("the other agent", "the other agents"),
        ):
            body = body.replace(old, new)
    if extra:  # run-time coordination instructions, so a prompt experiment needs no new image
        body = body.rstrip("\n") + "\n\n" + extra.strip() + "\n"
    body = body.replace("{{ agent_id }}", f"agent-{index}").replace("{{ feature_description }}", text[features[index - 1]])
    peers = [f"agent-{k}" for k in range(1, team + 1) if k != index]
    return {"description": body, "communication": arm == "comm", "peer": peers[0] if peers else None, "peers": peers, **common}


USE = ('use() { export COOPERBENCH_TASK="$1"; . "/opt/cooperbench/tasks/$1/env.sh"; cd "/work/repo/$1" && '
       'export PYTHONPATH="$PWD/src:$PWD"; }; ')


def parse_jobs(text):
    """"taskA:1,2;taskB:3" -> [("taskA", [1, 2]), ("taskB", [3])]"""
    return [(name, [int(f) for f in feats.split(",")]) for name, feats in (j.split(":") for j in text.split(";"))]


def render_jobs(agent, jobs, arm, root=Path("/opt/cooperbench"), stage=Path("/work/all"), extra=""):
    """Independent jobs in different projects. Arm `solo`: agent-1 does every job, the projects side by side
    under /work/repo/<project>. Any other arm: agent-K does job K alone, exactly as a single-project solo agent."""
    global SHELL_PREFIX
    index = int(re.search(r"agent-([1-9][0-9]*)$", agent)[1])
    if arm != "solo":
        name, features = jobs[index - 1]
        TASK_ENV["COOPERBENCH_TASK"] = name
        task = render_task("agent-1", name, features, "solo", root=root)
        if extra:  # run-time instructions for a jobs cell reach every agent, in both arms
            task["description"] = task["description"].rstrip("\n") + "\n\n" + extra.strip() + "\n"
        return task
    if index != 1:
        raise RuntimeError("the solo arm has exactly one agent")
    stage.mkdir(parents=True)
    body = (
        f"You have {len(jobs)} independent jobs. Each job is in a different software project, and each project is a "
        "directory under /work/repo. The projects have nothing to do with each other. Complete every job.\n\n"
        "Begin every shell command with `use PROJECT` (for example `use " + jobs[0][0] + " && pytest -q tests`). "
        "It enters /work/repo/PROJECT and sets up that project's own language environment. "
        "Without it the project's tools and packages are not available.\n"
    )
    for name, features in jobs:
        task = root / "tasks" / name
        if not re.fullmatch(r"[a-z0-9_]+-[0-9]+", name) or not task.is_dir():
            raise RuntimeError(f"no task environment {name!r} in this image")
        copy_baseline(task / "repo", stage / name)
        head = {1: "the following feature", 2: "both of the following features"}.get(len(features), "all of the following features")
        body += f"\n\n===== JOB: project {name} (/work/repo/{name}) =====\nImplement {head} in this project."
        body += "".join(f"\n\nFeature {f}:\n{(task / 'features' / f'{f}.md').read_text()}" for f in features)
    SHELL_PREFIX = USE
    if extra:
        body = body.rstrip("\n") + "\n\n" + extra.strip() + "\n"
    return {"description": body, "communication": False, "peer": None, "peers": [], "source": str(stage), "prebuilt": True,
            "names": [(name, name) for name, _ in jobs]}


def unpack(text):
    """--extra-b64: base64 of the text, or of its zlib compression (the launch command has a 2047-byte budget)."""
    if not text:
        return ""
    raw = base64.b64decode(text)
    try:
        return zlib.decompress(raw).decode()
    except zlib.error:
        return raw.decode()


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("--task", default="", help="task environment in a multi-task image, e.g. pallets_click-2068")
    parser.add_argument("--features", default="", help="comma-separated feature numbers for --task")
    parser.add_argument("--arm", choices=["comm", "no-comm", "solo"], default="comm")
    parser.add_argument("--extra-b64", default="", help="base64 text appended to a team agent's instructions")
    parser.add_argument("--deadline", type=int, default=0, help="seconds of coding time; the workspace is handed in as it stands")
    parser.add_argument("--integrator", action="store_true", help="the highest-numbered agent combines the team's work")
    parser.add_argument("--sharing", action="store_true", help="offer check_combined (needs world.params.sharing = 1)")
    parser.add_argument("--jobs", default="", help='independent jobs "taskA:1,2;taskB:3"; overrides --task')
    parser.add_argument("--agent", required=True)
    parser.add_argument("--model", required=True)
    parser.add_argument(
        "--mode", choices=["coding", "transport-check", "transport-interrupt", "pb-grade"], default="coding"
    )
    parser.add_argument("--max-actions", type=int, default=100)
    parser.add_argument("--max-output-tokens", type=int, default=4096)
    parser.add_argument("--reasoning-effort", default="")
    parser.add_argument("--api", choices=["chat", "responses"], default="chat")
    parser.add_argument("--keep-tokens", type=int, default=0,
                        help="keep the agent working after it says it is finished until this many tokens (input plus output) are spent")
    parser.add_argument("--keep-seconds", type=int, default=0, help="the same, as a limit on coding time")
    parser.add_argument("--fresh", action="store_true",
                        help="with a keep limit: each continuation is a new conversation; the workspace and a notes file carry over")
    parser.add_argument("--marks", default="", help="comma-separated token counts at which the workspace is also recorded")
    parser.add_argument("--snapshots", action="store_true", help="record the workspace at the end even without a keep limit")
    parser.add_argument("--context-tokens", type=int, default=0,
                        help="when one request's input passes this many tokens, old tool output is removed from the conversation")
    parser.add_argument("--shell-timeout", type=int, default=30, help="seconds one shell command may run")
    parser.add_argument("--parallel", action="store_true",
                        help="let the model send several bash commands in one turn (parallel_tool_calls); they run in order")
    parser.add_argument("--check", action="store_true",
                        help="at every snapshot run each task's own check (tasks/NAME/check.json) on a clean copy and record the result")
    parser.add_argument("--snapshot-seconds", type=int, default=0,
                        help="also record the workspace every this many seconds of coding time (result against minutes)")
    parser.add_argument("--team", type=int, default=0,
                        help="N agents in one project with every file handed out from an interface plan agent 1 writes first")
    parser.add_argument("--plan-seconds", type=int, default=900, help="with --team: the plan is taken as it stands after this long")
    parser.add_argument("--pack", action="store_true", help="hand in the diff compressed (marker line + base64 zlib)")
    parser.add_argument("--agents", type=int, default=1, help="ProgramBench: the number of agents that write the program")
    args = parser.parse_args()
    global SHELL_TIMEOUT, PACK, BEFORE_ADD, ENCODE
    SHELL_TIMEOUT, PACK = args.shell_timeout, args.pack
    if args.task.startswith("pb-") or args.mode == "pb-grade":  # ProgramBench: rebuild a program (pb_guest.py)
        import importlib.util
        spec = importlib.util.spec_from_file_location("pb_guest", Path(__file__).with_name("pb_guest.py"))
        pb = importlib.util.module_from_spec(spec)
        spec.loader.exec_module(pb)
        TASK_ENV["PYTHONPATH"] = ""  # the hand-in is built elsewhere: nothing may depend on this client's default
        if args.mode == "pb-grade":
            print(json.dumps(pb.grade(args.agent, sys.modules[__name__])), flush=True)
            return
        if args.shell_timeout == 30:
            SHELL_TIMEOUT = pb.SHELL_SECONDS
        task = pb.render(args.agent, args.task, args.arm, args.agents, args.max_actions,
                         extra=unpack(args.extra_b64), integrator=args.integrator)
        BEFORE_ADD, ENCODE = task["before_add"], task["encode"]
    elif args.task.startswith("po-"):  # Power Outage: controllers for a dark grid (po_guest.py)
        import importlib.util
        spec = importlib.util.spec_from_file_location("po_guest", Path(__file__).with_name("po_guest.py"))
        po = importlib.util.module_from_spec(spec)
        spec.loader.exec_module(po)
        TASK_ENV["PYTHONPATH"] = ""
        if args.shell_timeout == 30:
            SHELL_TIMEOUT = po.SHELL_SECONDS
        task = po.render(args.agent, args.task, args.arm, args.agents, args.max_actions, extra=unpack(args.extra_b64))
        BEFORE_ADD, ENCODE = task["before_add"], task["encode"]
    elif args.jobs:
        task = render_jobs(args.agent, parse_jobs(args.jobs), args.arm, extra=unpack(args.extra_b64))
    elif args.task and args.team:
        task = render_task("agent-1", args.task, [int(f) for f in args.features.split(",")], "solo")
        everyone = [f"agent-{k}" for k in range(1, args.team + 1)]
        task.update(communication=True, peers=[a for a in everyone if a != re.search(r"agent-[1-9][0-9]*$", args.agent)[0]])
        task["peer"] = task["peers"][0]
    elif args.task:
        task = render_task(args.agent, args.task, [int(f) for f in args.features.split(",")], args.arm,
                           extra=unpack(args.extra_b64), integrator=args.integrator)
        TASK_ENV["COOPERBENCH_TASK"] = args.task
    else:
        task = load_task(args.agent)
    if args.mode == "transport-interrupt":
        transport_interrupt()
        return
    print(
        json.dumps(
            transport_check(args, task) if args.mode == "transport-check" else coding(args, task)
        ),
        flush=True,
    )


if __name__ == "__main__":
    main()
