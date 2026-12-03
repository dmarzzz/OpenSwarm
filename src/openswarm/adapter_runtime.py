"""Explicit experimental adapter binding for the native mock integration.

The root supervisor selects and binds the pinned adapter. No selector or image
path is accepted by the guest-control protocol. This does not admit an adapter
to the installed worker CLI or establish real-provider compatibility.
"""
from __future__ import annotations

from dataclasses import asdict
import re

from .adapter_episode import capsule_adapter, diagnostic_episode
from .adapters import CODEX, PI
from .agents import nanocodex_episode
from .models.accounting import EVIDENCE_SCHEMA, usage_matches
from .replay import _decode
from .sandbox.firecracker import Artifact, SandboxError

PINS = {"codex": CODEX, "pi": PI}


def participant_episode(adapter, edge_address, edge_port, prompt, **options):
    if adapter == "nanocodex":
        return nanocodex_episode(edge_address, edge_port, prompt, **options)
    if type(adapter) is not str or adapter not in PINS:
        raise ValueError("only nanocodex, codex and pi participant recipes are supported")
    return diagnostic_episode(adapter, edge_address, edge_port, prompt, **options)


def adapter_image(manifest, adapter):
    """Validate root-supplied image metadata; the provider verifies image bytes."""
    if type(adapter) is not str or adapter not in PINS:
        raise ValueError("experimental native adapter must be codex or pi")
    try:
        pins = manifest["adapter_build"]["pins"]
        matches = [pin for pin in pins if type(pin) is dict and pin.get("name") == adapter]
        if len(matches) != 1 or matches[0] != asdict(PINS[adapter]):
            raise ValueError("image does not declare the exact selected distribution pin")
        from pathlib import Path
        value = manifest["artifacts"]["rootfs"]
        return Artifact(Path(value["path"]), value["sha256"])
    except (KeyError, TypeError) as error:
        raise ValueError("invalid pinned adapter image manifest") from error


class BoundAdapterRuntime:
    """Fixed broker-facing facade; all control/lifetime ownership stays in root."""

    def __init__(self, runtime, adapter, manifest, *, model="gpt-6-luna"):
        image = adapter_image(manifest, adapter)
        if runtime.handle.spec.rootfs != image:
            raise SandboxError("adapter image differs from the owned guest image")
        self._runtime, self.adapter, self.model = runtime, adapter, model
        lease = runtime.handle.network_lease
        self.edge_address, self.edge_port = lease.host_ip, lease.edge_port
        participant_episode(adapter, self.edge_address, self.edge_port, "validate binding", model=model)
        # Emergency cleanup needs the same original owned provider and handle.
        self.provider, self.handle = runtime.provider, runtime.handle

    def start_episode(self, argv, environment, *, deadline_s, output_limit_bytes):
        if capsule_adapter(argv) != self.adapter or environment:
            raise SandboxError("episode differs from the root-selected adapter")
        payload = _decode("".join(argv[2:]))
        prompt = payload["argv"][-1]
        if self.adapter == "pi":
            prefix = "Shared-world episode context:\n"
            if type(prompt) is not str or not prompt.startswith(prefix):
                raise SandboxError("pi prompt lacks its literal-message boundary")
            prompt = prompt[len(prefix):]
        expected = participant_episode(self.adapter, self.edge_address, self.edge_port, prompt,
            model=self.model, timeout_seconds=deadline_s, output_bytes=output_limit_bytes)
        if tuple(argv) != expected.argv:
            raise SandboxError("adapter capsule differs from the root-bound recipe")
        return self._runtime.start_adapter_diagnostic(argv, environment,
            deadline_s=deadline_s, output_limit_bytes=output_limit_bytes)

    def poll_episode(self, episode):
        return self._runtime.poll_episode(episode)

    def finish_episode(self, episode):
        return self._runtime.finish_episode(episode)

    def stop(self):
        return self._runtime.stop()


def check_native_evidence(receipt, accounting, adapter):
    """Check consistency of retained native mock evidence, not caller attestation.

The caller supplies root-retained receipt and edge-owned ledger export after
cleanup. This pure check does not open files or turn guest output into facts.
    """
    from .onebox import verified_participants
    try:
        adapter_image(receipt["manifest"], adapter)
        agents = receipt["agents"]
        if type(agents) is not list or not 1 <= len(agents) <= 50 \
                or any(type(agent) is not str or not re.fullmatch(r"[a-z0-9-]{1,40}/[a-z0-9-]{1,40}", agent) for agent in agents) \
                or len(set(agents)) != len(agents) \
                or receipt["ok"] is not True or receipt["errors"] != [] \
                or receipt["experimental_adapter"]["pin"] != asdict(PINS[adapter]) \
                or type(receipt["external_model_calls"]) is not int or receipt["external_model_calls"] != 0:
            raise ValueError("native adapter receipt is incomplete or unsuccessful")
        verified_participants(receipt["runner"], receipt["broker"], agents)
        final, scorer = receipt["final"], receipt["scorer"]
        if final["state"] != "closed" or final["task"] != "market" \
                or final["actionsUsed"] != {agent: 1 for agent in agents} \
                or final["actionsRefused"] != {agent: 0 for agent in agents} \
                or any(type(value) is not int for name in ("actionsUsed", "actionsRefused") for value in final[name].values()) \
                or scorer["ok"] is not True or scorer["final"] != final \
                or scorer["eventMismatches"] != 0 or scorer["scoreMismatches"] != 0 \
                or scorer["finalMismatch"] is not False or scorer["firstMismatch"] is not None \
                or not scorer["events"] == scorer["recordedEvents"] == final["events"] \
                or scorer["inputs"] != final["inputs"]:
            raise ValueError("native adapter world action or replay differs")
        teardown = receipt["teardown"]
        if len(teardown) != len(agents) or {item["agent"] for item in teardown} != set(agents) \
                or any(item.get(name) is not True for item in teardown
                       for name in ("vmm_gone", "cgroup_empty", "guest_cohort_proof")) \
                or any(item["network_release"].get(name) is not True for item in teardown
                       for name in ("tap_absent", "rules_absent")) \
                or receipt["egress_release"]["host_policy_absent"] is not True \
                or receipt["virtual_keys_revoked"] is not True:
            raise ValueError("native adapter teardown or key revocation is incomplete")
        models, run = receipt["models"], accounting["run"]
        attempts = accounting["attempts"]
        if models["uid"] != 65011 or models["ok"] is not True \
                or models["accountingReconciled"] is not True or accounting["reconciled"] is not True \
                or run["run_id"] != receipt["run_id"] or run["blocked"] is not False \
                or accounting.get("schema") != EVIDENCE_SCHEMA or models.get("usage_schema") != EVIDENCE_SCHEMA \
                or accounting["pending"] != 0 or models["pending"] != 0 \
                or len(attempts) != 3 * len(agents) or models["attempts"] != len(attempts) \
                or len({attempt["attempt_id"] for attempt in attempts}) != len(attempts):
            raise ValueError("native adapter accounting is incomplete or differs")
        by_agent = {agent: [] for agent in agents}
        for attempt in attempts:
            if attempt["agent"] not in by_agent or attempt["run_id"] != receipt["run_id"] \
                    or attempt["state"] != "terminal" or attempt["kind"] != "usage_verified" \
                    or type(attempt["key_hash"]) is not str or not re.fullmatch(r"[0-9a-f]{64}", attempt["key_hash"]) \
                    or not usage_matches(attempt["observation"], attempt["proxy_records"]):
                raise ValueError("native adapter attempt lacks actual successful proxy accounting")
            observation = attempt["observation"]
            if observation["status"] != 200 or observation["complete"] is not True \
                    or observation["bounded"] is not True or observation["client_gone"] is not False:
                raise ValueError("native adapter response did not complete")
            by_agent[attempt["agent"]].append(attempt)
        keys = set()
        for rows in by_agent.values():
            key_set = {row["key_hash"] for row in rows}
            if len(rows) != 3 or len(key_set) != 1 or keys & key_set:
                raise ValueError("native adapter calls or virtual-key identities are not separated")
            keys.update(key_set)
        return {"ok": True, "adapter": adapter, "run_id": receipt["run_id"], "agents": len(agents),
                "attempts": len(attempts), "pending": 0, "usage_schema": EVIDENCE_SCHEMA,
                "scope": "native mock integration; real-provider compatibility unproven"}
    except (KeyError, TypeError, IndexError) as error:
        raise ValueError("native adapter evidence has an invalid shape") from error
