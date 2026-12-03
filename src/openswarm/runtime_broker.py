"""Root-owned, fixed-operation guest control for the unprivileged runner.

The supervisor supplies admitted runtime objects; no paths, VM handles, provider
attributes or host commands are accepted from the client. Unix peer credentials
are the authority. This is local IPC, never a cross-host control protocol.
"""
from __future__ import annotations

import asyncio
import base64
from concurrent.futures import ThreadPoolExecutor
from dataclasses import dataclass, field
import hashlib
import os
from pathlib import Path
import re
import socket
import time

from .guest_executor import _drain
from .journal import encode
from .replay import _decode, _validate_json
from .runner import EpisodeResult, Policy
from .sandbox.firecracker import SandboxError
from .sandbox.runtime import GuestRuntime
from .services import peer_uid, trusted_socket_path

PROTOCOL = "openswarm.runtime-broker.v1"
ROOT_UID, RUNNER_UID = 0, 65015
REQUEST_LIMIT, RESPONSE_LIMIT = 128 << 10, 1500 << 10
OPERATION_SECONDS = 30
CLIENT_SECONDS = 60
_AGENT = re.compile(r"[a-z0-9-]{1,40}/[a-z0-9-]{1,40}")
_EPISODE = re.compile(r"episode-[0-9a-f]{16}")


class BrokerLost(RuntimeError):
    """The runner cannot establish the outcome; root cleanup remains required."""


@dataclass(frozen=True)
class RemoteEpisode:
    episode_id: str


@dataclass
class _Owned:
    runtime: object
    lock: asyncio.Lock = field(default_factory=asyncio.Lock)
    active: object | None = None
    started: float = 0
    count: int = 0
    failed: bool = False
    stopped: bool = False
    last: dict | None = None
    completed: int = 0
    proof: dict | None = None
    emergency_proof: dict | None = None


class RuntimeBroker:
    def __init__(self, path: Path, runtimes: dict, evidence, *, policy: Policy = Policy(),
                 connection_limit: int = 128):
        if type(runtimes) is not dict or not 1 <= len(runtimes) <= 1000 or any(
                type(agent) is not str or not _AGENT.fullmatch(agent) for agent in runtimes):
            raise ValueError("broker requires bounded infrastructure agent mappings")
        if len({id(runtime) for runtime in runtimes.values()}) != len(runtimes):
            raise ValueError("a runtime cannot belong to two agents")
        if not isinstance(policy, Policy) or type(connection_limit) is not int or not 1 <= connection_limit <= 256:
            raise ValueError("invalid broker policy or connection limit")
        self.path, self.evidence, self.policy = path, evidence, policy
        self.owned = {agent: _Owned(runtime) for agent, runtime in runtimes.items()}
        self.connection_limit, self.tasks = connection_limit, set()
        self.server = None
        self.closing = False
        self._kill_executor = ThreadPoolExecutor(max_workers=4, thread_name_prefix="guest-emergency")
        self._close_task = None

    async def start(self):
        if os.geteuid() != ROOT_UID or self.server is not None or self.closing:
            raise PermissionError("runtime broker requires its root owner")
        trusted_socket_path(self.path, ROOT_UID, existing=False)
        self.server = await asyncio.start_unix_server(self._connected, path=self.path, limit=REQUEST_LIMIT)
        os.chmod(self.path, 0o666)  # Authenticate kernel UID before reading a frame.
        return self

    def _connected(self, reader, writer):
        try:
            if self.closing or peer_uid(writer.get_extra_info("socket")) != RUNNER_UID \
                    or len(self.tasks) >= self.connection_limit:
                raise PermissionError("broker connection refused")
        except (OSError, RuntimeError):
            writer.close()
            return
        task = asyncio.create_task(self._serve(reader, writer))
        self.tasks.add(task)
        def finished(done):
            self.tasks.discard(done)
            if not done.cancelled():
                done.exception()  # Consume a failed/disconnected socket task.
        task.add_done_callback(finished)

    async def _invoke(self, owned, function, *args, **kwargs):
        task = asyncio.create_task(asyncio.to_thread(function, *args, **kwargs))
        try:
            return await asyncio.wait_for(asyncio.shield(task), OPERATION_SECONDS)
        except BaseException:
            owned.failed = True
            # A dispatched thread cannot be cancelled. Kill its owned VMM to
            # break control I/O, then drain it before another operation/cleanup.
            try:
                await self._emergency_stop(owned)
            finally:
                try:
                    await _drain(task)
                except BaseException:
                    pass
            raise

    async def _emergency_stop(self, owned):
        # An emergency kill must not queue behind the very control calls that
        # timed out. Its provider path also avoids the guest runtime's lock.
        if owned.emergency_proof is not None:
            return owned.emergency_proof
        future = asyncio.get_running_loop().run_in_executor(
            self._kill_executor, owned.runtime.provider.emergency_stop, owned.runtime.handle)
        result = await _drain(future)
        if type(result) is not dict or result.get("vmm_gone") is not True \
                or result.get("cgroup_empty") is not True \
                or result.get("guest_cohort_proof") is not False:
            raise SandboxError("emergency host teardown not proven")
        owned.emergency_proof = result
        owned.active, owned.stopped, owned.failed = None, True, True
        self.evidence.event({"kind": "broker.emergency-host-stop", "proof": result})
        return result

    async def _stop(self, owned):
        if owned.emergency_proof is not None:
            # Host death cannot manufacture the missing guest receipt. A STOP
            # client sees the failed cohort proof, while root can safely finish
            # cleanup without dispatching another RPC to a dead VM.
            return {"cohort_empty": False, "vmm_gone": True}
        if owned.stopped:
            return {"cohort_empty": True}
        result = await self._invoke(owned, owned.runtime.stop)
        if type(result) is not dict or result.get("cohort_empty") is not True:
            owned.failed = True
            await self._emergency_stop(owned)
            raise SandboxError("owned cohort teardown not proven")
        owned.active, owned.stopped = None, True
        return {"cohort_empty": True}

    async def _dispatch(self, request):
        if type(request) is not dict or set(request) != {"protocol", "operation", "agent", "params"} \
                or request["protocol"] != PROTOCOL or type(request["params"]) is not dict \
                or type(request["operation"]) is not str \
                or type(request["agent"]) is not str or request["agent"] not in self.owned:
            raise ValueError("invalid broker envelope or agent scope")
        agent, operation, params = request["agent"], request["operation"], request["params"]
        owned = self.owned[agent]
        # Refuse queued operations: a runner cannot exhaust root worker threads
        # or race STOP with START for the same guest.
        if owned.lock.locked():
            raise RuntimeError("owned runtime is busy")
        async with owned.lock:
            if operation == "STOP" and not params:
                return await self._stop(owned)
            if owned.failed or owned.stopped or self.closing:
                raise RuntimeError("owned runtime is failed or stopped")
            if operation == "START":
                if set(params) != {"argv", "environment", "deadline_s", "output_limit_bytes"}:
                    raise ValueError("invalid START fields")
                GuestRuntime._launch_tokens(**params)
                if params["deadline_s"] > self.policy.episode_seconds \
                        or params["output_limit_bytes"] > self.policy.output_bytes \
                        or owned.count >= self.policy.max_episodes or owned.active is not None:
                    raise ValueError("START exceeds owned episode policy")
                # Ownership of the runtime precedes dispatch. GuestRuntime also
                # owns its new handle before its guest START request is sent.
                owned.count += 1
                owned.started = time.monotonic()
                owned.last = None
                self.evidence.event({"kind": "broker.start", "agent": agent, "episode": owned.count})
                owned.active = await self._invoke(owned, owned.runtime.start_episode, **params)
                if not _EPISODE.fullmatch(owned.active.episode_id):
                    owned.failed = True
                    await self._stop(owned)
                    raise SandboxError("invalid root episode identity")
                return {"episode_id": owned.active.episode_id}
            if operation not in {"POLL", "FINISH"} or set(params) != {"episode_id"} \
                    or type(params["episode_id"]) is not str or not _EPISODE.fullmatch(params["episode_id"]):
                raise ValueError("invalid owned episode operation")
            if operation == "FINISH" and owned.last is not None \
                    and owned.last["outcome"]["episode_id"] == params["episode_id"]:
                return owned.last  # Lost FINISH reply: retained bytes, no repeat collection.
            if owned.active is None or owned.active.episode_id != params["episode_id"]:
                raise PermissionError("episode does not belong to this active agent")
            if operation == "POLL":
                return await self._invoke(owned, owned.runtime.poll_episode, owned.active)
            value = await self._invoke(owned, owned.runtime.finish_episode, owned.active)
            outcome = GuestRuntime._validate_state(value["outcome"], owned.active)
            if outcome["state"] == "running":
                owned.failed = True
                await self._stop(owned)
                raise SandboxError("completed cohort still reports running")
            result = EpisodeResult(
                owned.active.episode_id, value["cohort_empty"],
                outcome["exit_code"] if outcome["state"] == "exited" else None,
                outcome["state"] == "deadline", value["output_truncated"] or outcome["state"] == "output-limit",
                int((time.monotonic() - owned.started) * 1000), value["stdout"], value["stderr"],
            )
            try:
                result.verify(Policy(output_bytes=owned.active.output_limit_bytes))
                self.evidence.retain_episode(result)
                self.evidence.event({"kind": "broker.finish", "agent": agent,
                    "episode_id": result.episode_id, "cohort_empty": True, "outcome": outcome,
                    "stdout_sha256": hashlib.sha256(result.stdout).hexdigest(),
                    "stderr_sha256": hashlib.sha256(result.stderr).hexdigest(),
                    "output_truncated": value["output_truncated"]})
            except BaseException:
                owned.failed = True
                await self._stop(owned)
                raise
            owned.last = {"cohort_empty": True, "outcome": outcome,
                          "output_truncated": value["output_truncated"],
                          "stdout_base64": base64.b64encode(result.stdout).decode("ascii"),
                          "stderr_base64": base64.b64encode(result.stderr).decode("ascii")}
            owned.completed += 1
            owned.proof = {"episode_id": result.episode_id, "cohort_empty": True,
                           "outcome": dict(outcome), "output_truncated": value["output_truncated"],
                           "stdout": {"bytes": len(result.stdout), "sha256": hashlib.sha256(result.stdout).hexdigest()},
                           "stderr": {"bytes": len(result.stderr), "sha256": hashlib.sha256(result.stderr).hexdigest()}}
            owned.active = None
            return owned.last

    def summary(self):
        """Root-owned snapshot; read on the broker's event loop after worker exit."""
        import copy
        return {agent: {"started": owned.count, "completed": owned.completed,
                        "failed": owned.failed, "busy": owned.lock.locked(),
                        "active": owned.active.episode_id if owned.active is not None else None,
                        "stopped": owned.stopped, "last": copy.deepcopy(owned.proof),
                        "emergency_host_teardown": copy.deepcopy(owned.emergency_proof)}
                for agent, owned in self.owned.items()}

    async def _serve(self, reader, writer):
        call = gone = None
        request = None
        try:
            async with asyncio.timeout(2):
                raw = await reader.readline()
            if not raw.endswith(b"\n") or len(raw) > REQUEST_LIMIT:
                raise ValueError("broker frame is incomplete or oversized")
            request = _decode(raw)
            _validate_json(request, max_nodes=8192, max_text_chars=REQUEST_LIMIT)
            call = asyncio.create_task(self._dispatch(request))
            gone = asyncio.create_task(reader.read(1))
            done, _ = await asyncio.wait((call, gone), return_when=asyncio.FIRST_COMPLETED)
            if gone in done:
                # Dispatch is never abandoned after loss of its response channel.
                try:
                    await _drain(call)
                finally:
                    if type(request) is dict and type(request.get("agent")) is str \
                            and request["agent"] in self.owned:
                        owned = self.owned[request["agent"]]
                        async with owned.lock:
                            owned.failed = True
                            await self._stop(owned)
                return
            result = await call
            payload = encode({"protocol": PROTOCOL, "ok": True, "result": result})
            if len(payload) > RESPONSE_LIMIT:
                raise OverflowError("broker response exceeds its bound")
            writer.write(payload)
            async with asyncio.timeout(2):
                await writer.drain()
        except Exception as error:
            # No paths, raw output or arbitrary exception messages cross this channel.
            try:
                writer.write(encode({"protocol": PROTOCOL, "ok": False, "error": type(error).__name__}))
                async with asyncio.timeout(1):
                    await writer.drain()
            except (OSError, TimeoutError):
                pass
        finally:
            if call is not None and not call.done():
                try:
                    await _drain(call)
                except BaseException:
                    pass
            if gone is not None:
                gone.cancel()
                await asyncio.gather(gone, return_exceptions=True)
            writer.close()
            try:
                async with asyncio.timeout(1):
                    await writer.wait_closed()
            except (OSError, TimeoutError):
                writer.transport.abort()

    async def close(self):
        if self._close_task is None:
            self._close_task = asyncio.create_task(self._close())
        try:
            return await _drain(self._close_task)
        finally:
            # _close drains accepted work and all emergency futures first.
            self._kill_executor.shutdown(wait=False)

    async def _close(self):
        self.closing = True
        if self.server is not None:
            self.server.close()
            await self.server.wait_closed()
        # Parent stops the runner first. Accepted root work is drained, never
        # cancelled into a latent START after cohort cleanup.
        await asyncio.gather(*tuple(self.tasks), return_exceptions=True)
        semaphore = asyncio.Semaphore(8)
        async def stop_owned(owned):
            async with semaphore, owned.lock:
                await self._stop(owned)
        results = await asyncio.gather(*(stop_owned(owned) for owned in self.owned.values()),
                                       return_exceptions=True)
        errors = [result for result in results if isinstance(result, BaseException)]
        if errors:
            raise RuntimeError("one or more broker cohorts required failed-control teardown") from errors[0]


class _RemoteStop:
    def __init__(self, remote):
        self.remote = remote

    def stop(self, handle):
        if handle is not self.remote:
            raise PermissionError("invalid remote runtime handle")
        # This is another owned STOP, never a runner-side claim of VMM death.
        return self.remote.stop()

    def emergency_stop(self, handle):
        # The runner has no host kill authority. Root still owns the emergency
        # path; inability to reach it remains an unknown/failed outcome.
        return self.stop(handle)


class RuntimeRemote:
    def __init__(self, path: Path, agent: str):
        if type(agent) is not str or not _AGENT.fullmatch(agent):
            raise ValueError("invalid infrastructure agent")
        self.path, self.agent = path, agent
        self.provider, self.handle = _RemoteStop(self), self
        self._active = None

    def _call(self, operation, **params):
        raw = encode({"protocol": PROTOCOL, "operation": operation, "agent": self.agent, "params": params})
        if len(raw) > REQUEST_LIMIT:
            raise ValueError("broker request exceeds its bound")
        try:
            trusted_socket_path(self.path, ROOT_UID, existing=True)
            deadline = time.monotonic() + CLIENT_SECONDS
            with socket.socket(socket.AF_UNIX, socket.SOCK_STREAM) as channel:
                channel.settimeout(CLIENT_SECONDS)
                channel.connect(str(self.path))
                if peer_uid(channel) != ROOT_UID:
                    raise PermissionError("runtime broker kernel UID is not root")
                channel.sendall(raw)
                chunks = bytearray()
                while not chunks.endswith(b"\n"):
                    remaining = deadline - time.monotonic()
                    if remaining <= 0:
                        raise TimeoutError("broker response deadline")
                    channel.settimeout(remaining)
                    chunk = channel.recv(min(65536, RESPONSE_LIMIT + 1 - len(chunks)))
                    if not chunk or len(chunks) + len(chunk) > RESPONSE_LIMIT:
                        raise BrokerLost("broker response incomplete or oversized")
                    chunks.extend(chunk)
                # The response may include 1 MiB binary output as base64, so
                # decode under an explicit larger text budget than world input.
                reply = _decode(bytes(chunks))
                _validate_json(reply, max_nodes=4096, max_text_chars=RESPONSE_LIMIT)
        except PermissionError:
            raise
        except (OSError, ValueError) as error:
            raise BrokerLost("broker connection or frame failed; outcome may be unknown") from error
        if type(reply) is not dict or reply.get("protocol") != PROTOCOL or type(reply.get("ok")) is not bool:
            raise BrokerLost("invalid broker envelope")
        if reply["ok"] and set(reply) == {"protocol", "ok", "result"}:
            return reply["result"]
        if not reply["ok"] and set(reply) == {"protocol", "ok", "error"}:
            raise BrokerLost("root broker refused or failed the operation")
        raise BrokerLost("invalid broker result")

    def start_episode(self, argv, environment, *, deadline_s, output_limit_bytes):
        if self._active is not None:
            raise RuntimeError("remote episode is already active")
        result = self._call("START", argv=list(argv), environment=environment,
                            deadline_s=deadline_s, output_limit_bytes=output_limit_bytes)
        if type(result) is not dict or set(result) != {"episode_id"} \
                or type(result["episode_id"]) is not str or not _EPISODE.fullmatch(result["episode_id"]):
            raise BrokerLost("invalid root episode identity")
        self._active = RemoteEpisode(result["episode_id"])
        return self._active

    def _owned(self, episode):
        if episode is not self._active:
            raise PermissionError("unknown remote episode handle")

    def poll_episode(self, episode):
        self._owned(episode)
        return GuestRuntime._validate_state(self._call("POLL", episode_id=episode.episode_id), episode)

    def finish_episode(self, episode):
        self._owned(episode)
        value = self._call("FINISH", episode_id=episode.episode_id)
        if type(value) is not dict or set(value) != {"cohort_empty", "outcome", "output_truncated",
                                                    "stdout_base64", "stderr_base64"} \
                or value["cohort_empty"] is not True or type(value["output_truncated"]) is not bool:
            raise BrokerLost("invalid root completion evidence")
        outcome = GuestRuntime._validate_state(value["outcome"], episode)
        if outcome["state"] == "running":
            raise BrokerLost("root returned a running completion")
        try:
            stdout = base64.b64decode(value["stdout_base64"], validate=True)
            stderr = base64.b64decode(value["stderr_base64"], validate=True)
        except (ValueError, TypeError) as error:
            raise BrokerLost("invalid root output encoding") from error
        if len(stdout) + len(stderr) > 1 << 20:
            raise BrokerLost("root output exceeds its aggregate bound")
        self._active = None
        return {"cohort_empty": True, "outcome": outcome, "output_truncated": value["output_truncated"],
                "stdout": stdout, "stderr": stderr}

    def stop(self):
        value = self._call("STOP")
        if value != {"cohort_empty": True}:
            raise BrokerLost("owned cohort teardown not proven")
        self._active = None
        return value
