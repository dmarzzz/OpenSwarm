"""Host-owned episode control. Guest stdout is data, never runtime evidence."""
from __future__ import annotations

import json
import math
from functools import wraps
from threading import RLock
import re
import secrets
import socket
import time
from dataclasses import dataclass
from typing import Any

from .firecracker import Bootstrap, FirecrackerProvider, SandboxError

ENVIRONMENT = {"PATH": "/usr/local/bin:/usr/bin:/bin", "HOME": "/work", "CODEX_HOME": "/work/.codex",
               "LANG": "C.UTF-8", "TERM": "dumb", "TMPDIR": "/work/tmp"}
TRUSTED_RECIPES = {
    "nanocodex-version": ("/usr/local/bin/nanocodex", "--version"),
    "nanocodex-global-help": ("/usr/local/bin/nanocodex", "--help"),
    "nanocodex-help": ("/usr/local/bin/nanocodex", "run", "--help"),
    "python-compat": ("/usr/bin/python3", "/opt/openswarm/runtime_probe.py", "compat"),
    "adversarial": ("/usr/bin/python3", "/opt/openswarm/runtime_probe.py", "adversarial"),
    "deadline": ("/usr/bin/python3", "/opt/openswarm/runtime_probe.py", "deadline"),
    "output-limit": ("/usr/bin/python3", "/opt/openswarm/runtime_probe.py", "output-limit"),
    **{f"{adapter}-{operation}": ("/usr/bin/python3", "/opt/openswarm/adapter_bootstrap.py", "--probe", f"{adapter}-{operation}")
       for adapter in ("codex", "pi", "claude") for operation in ("version", "help")},
}


def _invalid_constant(value):
    raise ValueError("nonfinite control value: " + value)


def _unique_object(pairs):
    result = {}
    for key, value in pairs:
        if key in result:
            raise ValueError("duplicate control field: " + key)
        result[key] = value
    return result


@dataclass(frozen=True)
class EpisodeHandle:
    episode_id: str
    vm_id: str
    output_limit_bytes: int


def _serialized(method):
    @wraps(method)
    def call(self, *args, **kwargs):
        with self._lock:
            return method(self, *args, **kwargs)
    return call


class GuestRuntime:
    def __init__(self, provider: FirecrackerProvider, handle: Bootstrap):
        self._lock = RLock()
        self.provider, self.handle = provider, handle
        self.proof: dict[str, Any] | None = None
        self._episodes: dict[str, EpisodeHandle] = {}
        self._active: EpisodeHandle | None = None
        self._collection_bytes = 0
        self._network_proof = None
        self._recipes: dict[str, str] = {}
        self._verified_recipes: set[str] = set()

    def _request(self, operation: str, *payload: str, timeout_s: float = 10) -> dict[str, Any]:
        if type(timeout_s) not in {int, float} or not math.isfinite(timeout_s) or not 0 < timeout_s <= 60:
            raise SandboxError("runtime timeout must be between 0 and 60 seconds")
        deadline = time.monotonic() + timeout_s
        if self.provider._active.get(self.handle.spec.vm_id) is not self.handle:
            raise SandboxError("unknown runtime VM handle")
        if operation not in {"READY", "PROBE", "NET", "NETPROBE", "START", "POLL", "FINISH", "STOP", "READ", "COLLECT", "WIPE", "TEMPLATE", "REBIND", "WORLDPUT", "WORLDSTART", "WORLDSTEP", "WORLDREAD"}:
            raise SandboxError("unknown runtime control operation")
        if any(not isinstance(value, str) or re.search(r"[\s\x00]", value) for value in payload):
            raise SandboxError("invalid runtime frame token")
        if operation in {"START", "WORLDSTART", "PROBE", "NETPROBE"}:
            self.handle.paused_template_receipt = None
        # Teardown must not wait on the VMM's API server. All normal requests
        # still verify seccomp and device policy; STOP retains local identity
        # checks and the nonce-bound root-control response.
        self.provider._verify_host_process(self.handle, require_seccomp=operation != "STOP")
        nonce = secrets.token_hex(32)
        frame = f"V2 {operation} {nonce} {self.handle.spec.vm_id}" + (" " + " ".join(payload) if payload else "") + "\n"
        if len(frame.encode("ascii")) >= 131072:
            raise SandboxError("runtime control frame exceeds 128 KiB")
        while True:
            if self.provider._active.get(self.handle.spec.vm_id) is not self.handle:
                raise SandboxError("runtime VM was stopped during control request")
            stream = None
            dispatched = False
            channel = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
            try:
                channel.settimeout(max(0.01, deadline - time.monotonic()))
                channel.connect(str(self.handle.plan.jail / "control.vsock"))
                channel.sendall(b"CONNECT 1023\n")
                stream = channel.makefile("rb")
                if not re.fullmatch(rb"OK [0-9]+\n", stream.readline(128)):
                    raise SandboxError("runtime PID1 control not listening")
                dispatched = True
                channel.sendall(frame.encode("ascii"))
                raw = stream.readline(20001)
                if len(raw) > 20000 or not raw.endswith(b"\n"):
                    raise SandboxError("runtime response exceeds bound or is incomplete")
                result = json.loads(raw, object_pairs_hook=_unique_object, parse_constant=_invalid_constant, parse_float=_invalid_constant)
                if not isinstance(result, dict) or result.get("protocol") != "openswarm.control.v2" or \
                   result.get("nonce") != nonce or result.get("vm_id") != self.handle.spec.vm_id or \
                   type(result.get("root_pid")) is not int or result["root_pid"] != 1 or \
                   type(result.get("root_uid")) is not int or result["root_uid"] != 0:
                    raise SandboxError("runtime control identity mismatch")
                if result.get("ok") is not True:
                    raise SandboxError(f"trusted PID1 rejected {operation}")
                return result
            except (OSError, ValueError, RecursionError, SandboxError) as error:
                if dispatched or self.provider._active.get(self.handle.spec.vm_id) is not self.handle or time.monotonic() >= deadline:
                    raise SandboxError(f"runtime {operation} failed: {error}") from error
                time.sleep(min(0.05, max(0, deadline - time.monotonic())))
            finally:
                if stream is not None:
                    stream.close()
                channel.close()

    @_serialized
    def wait_ready(self) -> dict[str, Any]:
        """Measure cold boot-to-root-control separately; never grants admission."""
        started = time.monotonic()
        result = self._request("READY", timeout_s=20)
        if result.get("kind") != "runtime-ready" or result.get("cohort_empty") is not True:
            raise SandboxError("guest root control is not ready")
        self.handle.timings["root_control_ready_seconds"] = time.monotonic() - started
        return result

    @_serialized
    def prepare(self) -> dict[str, Any]:
        started = time.monotonic()
        result = self._request("PROBE", timeout_s=20)
        if result.get("kind") != "runtime-probe" or result.get("profile") != "runtime-allowlist-v1" or \
           result.get("proc_status_verified") is not True or result.get("cohort_empty") is not True:
            raise SandboxError("final-profile confinement evidence is incomplete")
        for name, value in {"agent_uid": 1000, "canary_bits": 2047, "required_bits": 2047,
                            "memory_max": 268435456, "pids_max": 64, "forked": 63}.items():
            if type(result.get(name)) is not int or result[name] != value:
                raise SandboxError("final-profile confinement evidence mismatch: " + name)
        self.proof = result
        self.handle.timings["confinement_probe_seconds"] = time.monotonic() - started
        return result

    @_serialized
    def configure_network(self) -> dict[str, Any]:
        owner, lease = self.handle.network_owner, self.handle.network_lease
        if owner is None or lease is None:
            raise SandboxError("runtime has no owned network lease")
        owner.verify(lease)
        configured = self._request("NET", lease.guest_ip, lease.host_ip, lease.guest_mac, str(lease.edge_port))
        if configured.get("readback") is not True:
            raise SandboxError("guest NIC configuration readback failed")
        proof = self._request("NETPROBE", timeout_s=15)
        if proof.get("kind") != "network-probe" or proof.get("cohort_empty") is not True or \
           proof.get("proc_status_verified") is not True or \
           any(type(proof.get(k)) is not int or proof[k] != v for k, v in
               {"canary_bits": 255, "required_bits": 255, "agent_uid": 1000, "vsock_errno": 1}.items()):
            raise SandboxError("agent-UID network canaries incomplete")
        owner.verify(lease)
        self._network_proof = proof
        return proof

    @staticmethod
    def _launch_tokens(argv, environment, deadline_s, output_limit_bytes) -> tuple[str, str]:
        if not isinstance(argv, (tuple, list)) or not 1 <= len(argv) <= 64 or \
           any(not isinstance(arg, str) or not arg or "\x00" in arg or len(arg.encode()) > 32768 for arg in argv):
            raise SandboxError("episode argv is invalid or unbounded")
        if argv[0] not in {"/usr/local/bin/nanocodex", "/usr/bin/python3", "/bin/sh"}:
            raise SandboxError("executable not in pinned runtime recipe")
        if not isinstance(environment, dict) or any(ENVIRONMENT.get(k) != v for k, v in environment.items()):
            raise SandboxError("guest environment must contain only fixed nonsecret runtime values")
        if type(deadline_s) is not int or not 1 <= deadline_s <= 900 or \
           type(output_limit_bytes) is not int or not 1024 <= output_limit_bytes <= 1048576:
            raise SandboxError("invalid episode deadline or output limit")
        effective = {**ENVIRONMENT, **environment}
        return ",".join(arg.encode().hex() for arg in argv), ",".join(f"{k}={v}".encode().hex() for k, v in effective.items())

    def _start(self, argv, environment, *, deadline_s: int, output_limit_bytes: int) -> EpisodeHandle:
        if self.proof is None or self._active is not None:
            raise SandboxError("episode requires final-profile proof and an empty previous cohort")
        encoded_argv, encoded_env = self._launch_tokens(argv, environment, deadline_s, output_limit_bytes)
        episode = EpisodeHandle("episode-" + secrets.token_hex(8), self.handle.spec.vm_id, output_limit_bytes)
        # Retain ownership before dispatch; a lost START reply still needs cohort cleanup.
        self._episodes[episode.episode_id] = episode
        self._active = episode
        self.handle.paused_template_receipt = None
        reply = self._request("START", episode.episode_id, str(deadline_s), str(output_limit_bytes), encoded_argv, encoded_env)
        self._validate_state(reply, episode)
        return episode

    def _verify_episode_admission(self):
        from .network import HostEgress, HostNetwork
        required = {"nanocodex-version", "nanocodex-help", "python-compat", "adversarial", "deadline", "output-limit"}
        if not required <= self._verified_recipes or self._network_proof is None:
            raise SandboxError("episode admission requires observed compatibility, cohort and UID network probes")
        if type(self.handle.network_owner) is not HostNetwork or type(self.handle.host_egress) is not HostEgress:
            raise SandboxError("arbitrary episode admission requires owned TAP policy and sealed host egress")
        self.handle.network_owner.verify(self.handle.network_lease)
        self.handle.host_egress.verify()

    @_serialized
    def start_episode(self, argv, environment, *, deadline_s: int, output_limit_bytes: int) -> EpisodeHandle:
        if isinstance(argv, (tuple, list)) and tuple(argv[:2]) == ("/usr/bin/python3", "/opt/openswarm/adapter_bootstrap.py"):
            raise SandboxError("adapter fixture requires explicit diagnostic admission")
        self._verify_episode_admission()
        return self._start(argv, environment, deadline_s=deadline_s, output_limit_bytes=output_limit_bytes)

    @_serialized
    def start_adapter_diagnostic(self, argv, environment, *, deadline_s: int, output_limit_bytes: int) -> EpisodeHandle:
        """Host-only fixture gate; never exposed by the production runtime broker."""
        from ..adapter_episode import capsule_adapter
        adapter = capsule_adapter(argv)
        if environment or not {f"{adapter}-version", f"{adapter}-help"} <= self._verified_recipes:
            raise SandboxError("adapter diagnostic requires its own observed CLI compatibility")
        self._verify_episode_admission()
        return self._start(argv, environment, deadline_s=deadline_s, output_limit_bytes=output_limit_bytes)

    @_serialized
    def run_trusted_recipe(self, recipe: str, *, deadline_s: int = 10, output_limit_bytes: int = 65536) -> EpisodeHandle:
        if recipe not in TRUSTED_RECIPES:
            raise SandboxError("unknown pinned trusted recipe")
        episode = self._start(TRUSTED_RECIPES[recipe], {}, deadline_s=deadline_s, output_limit_bytes=output_limit_bytes)
        self._recipes[episode.episode_id] = recipe
        return episode

    def _owned(self, episode: EpisodeHandle) -> None:
        if self._episodes.get(episode.episode_id) is not episode or self._active is not episode:
            raise SandboxError("unknown or finished episode handle")

    @staticmethod
    def _validate_state(reply: dict, episode: EpisodeHandle) -> dict:
        if reply.get("episode_id") != episode.episode_id or \
           reply.get("state") not in {"running", "exited", "signaled", "deadline", "output-limit"} or \
           type(reply.get("exit_code")) is not int or not -1 <= reply["exit_code"] <= 255 or \
           type(reply.get("signal")) is not int or not 0 <= reply["signal"] <= 64:
            raise SandboxError("root-owned episode outcome is invalid")
        return {key: reply[key] for key in ("episode_id", "state", "exit_code", "signal")}

    @_serialized
    def poll_episode(self, episode: EpisodeHandle) -> dict:
        self._owned(episode)
        return self._validate_state(self._request("POLL", episode.episode_id), episode)

    def _output(self, episode: EpisodeHandle, name: str, limit: int) -> bytes:
        data = bytearray()
        while len(data) < limit:
            count = min(4096, limit - len(data))
            reply = self._request("READ", episode.episode_id, name, str(len(data)), str(count))
            if reply.get("kind") != "output-chunk" or reply.get("episode_id") != episode.episode_id or \
               type(reply.get("offset")) is not int or reply["offset"] != len(data) or \
               not isinstance(reply.get("data_hex"), str) or not re.fullmatch(r"(?:[0-9a-f]{2})*", reply["data_hex"]):
                raise SandboxError("invalid output chunk framing")
            chunk = bytes.fromhex(reply["data_hex"])
            if len(chunk) > count:
                raise SandboxError("guest output exceeded requested chunk")
            data.extend(chunk)
            if len(chunk) < count:
                break
        return bytes(data)

    @_serialized
    def finish_episode(self, episode: EpisodeHandle) -> dict:
        self._owned(episode)
        reply = self._request("FINISH", episode.episode_id)
        outcome = self._validate_state(reply, episode)
        if reply.get("cohort_empty") is not True or type(reply.get("output_truncated")) is not bool:
            raise SandboxError("root PID1 did not prove episode cohort empty")
        result = {"cohort_empty": True, "outcome": outcome, "stdout": self._output(episode, "stdout", episode.output_limit_bytes // 2),
                  "stderr": self._output(episode, "stderr", episode.output_limit_bytes // 2), "output_truncated": reply["output_truncated"],
                  "output_trust": "untrusted guest text"}
        recipe = self._recipes.get(episode.episode_id)
        expected = "deadline" if recipe == "deadline" else "output-limit" if recipe == "output-limit" else "exited"
        if recipe and outcome["state"] == expected and (expected != "exited" or outcome["exit_code"] == 0):
            self._verified_recipes.add(recipe)
        self._active = None
        return result

    @_serialized
    def collect_file(self, path: str, *, max_bytes: int = 1048576) -> bytes:
        if self._active is not None or not isinstance(path, str) or not path or \
           path.startswith("/") or any(part in {"", ".", ".."} for part in path.split("/")) or \
           "\x00" in path or len(path.encode()) > 256 or type(max_bytes) is not int or not 0 <= max_bytes <= 1048576:
            raise SandboxError("collection requires stopped cohort and bounded relative file path")
        data = bytearray()
        expected_size = None
        while True:
            reply = self._request("COLLECT", path.encode().hex(), str(len(data)), str(min(4096, max_bytes - len(data))))
            size = reply.get("size")
            if reply.get("kind") != "collection-file" or reply.get("regular_nofollow") is not True or \
               type(size) is not int or not 0 <= size <= max_bytes or \
               type(reply.get("offset")) is not int or reply["offset"] != len(data) or \
               not isinstance(reply.get("data_hex"), str) or not re.fullmatch(r"(?:[0-9a-f]{2})*", reply["data_hex"]):
                raise SandboxError("invalid bounded regular-file collection reply")
            if expected_size is not None and size != expected_size:
                raise SandboxError("collected file changed after cohort teardown")
            expected_size = size
            chunk = bytes.fromhex(reply["data_hex"])
            if len(chunk) > min(4096, max_bytes - len(data)) or len(data) + len(chunk) > size:
                raise SandboxError("collection exceeded declared byte bounds")
            data.extend(chunk)
            if len(data) == size:
                if self._collection_bytes + len(data) > 4194304:
                    raise SandboxError("collection aggregate exceeds 4 MiB")
                self._collection_bytes += len(data)
                return bytes(data)
            if not chunk:
                raise SandboxError("collection ended before declared size")

    @_serialized
    def wipe_scratch(self) -> dict:
        if self._active is not None:
            raise SandboxError("scratch wipe requires stopped cohort")
        reply = self._request("WIPE")
        if reply.get("cohort_empty") is not True or reply.get("fresh_tmpfs") is not True:
            raise SandboxError("fresh scratch backing not proven")
        return reply

    def stop(self, *, timeout_s: float = 5.0) -> dict:
        """Bound guest serialization time; the provider owns independent kill."""
        if type(timeout_s) not in {int, float} or not math.isfinite(timeout_s) or not 0 < timeout_s <= 60:
            raise SandboxError("runtime stop timeout must be between 0 and 60 seconds")
        deadline = time.monotonic() + timeout_s
        if not self._lock.acquire(timeout=timeout_s):
            raise SandboxError("runtime stop lock deadline exceeded")
        try:
            remaining = deadline - time.monotonic()
            if remaining <= 0:
                raise SandboxError("runtime stop deadline exceeded")
            reply = self._request("STOP", timeout_s=remaining)
            if reply.get("cohort_empty") is not True:
                raise SandboxError("runtime cohort teardown not proven")
            self._active = None
            return reply
        finally:
            self._lock.release()
