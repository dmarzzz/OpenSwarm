"""Experimental guest-only launch capsules for pinned adapter diagnostics.

This does not admit an adapter to the production runner. The caller still
needs the image, final-profile, network, mock-wire and accounting gates.
"""
from __future__ import annotations

import json

from .adapters import codex_recipe, pi_recipe
from .agents import Episode


def capsule_adapter(argv) -> str:
    from .replay import _decode
    if not isinstance(argv, (tuple, list)) or not 3 <= len(argv) <= 8 or \
            tuple(argv[:2]) != ("/usr/bin/python3", "/opt/openswarm/adapter_bootstrap.py") or \
            any(not isinstance(part, str) or len(part) > 8192 for part in argv[2:]):
        raise ValueError("invalid bounded adapter capsule")
    payload = _decode("".join(argv[2:]))
    programs = {"codex": "/usr/local/bin/codex", "pi": "/opt/openswarm/agents/pi/pi"}
    if not isinstance(payload, dict) or set(payload) != {"adapter", "argv", "env", "files"} or \
            not isinstance(payload["adapter"], str) or payload["adapter"] not in programs or not isinstance(payload["argv"], list) or \
            not payload["argv"] or payload["argv"][0] != programs[payload["adapter"]]:
        raise ValueError("capsule must name its exact Responses adapter")
    return payload["adapter"]


def diagnostic_episode(kind: str, edge_address: str, edge_port: int, prompt: str, **options) -> Episode:
    if kind not in {"codex", "pi"}:
        raise ValueError("only Responses adapters have a diagnostic episode; Messages is unsupported")
    recipe = {"codex": codex_recipe, "pi": pi_recipe}[kind](edge_address, edge_port, prompt, **options)
    payload = json.dumps({"adapter": kind, "argv": recipe.command, "env": dict(recipe.guest_environment),
                          "files": [{"path": item.path, "content": item.content} for item in recipe.config_files]},
                         sort_keys=True, separators=(",", ":"), ensure_ascii=True, allow_nan=False)
    if len(payload) > 48 << 10:
        raise ValueError("encoded adapter launch exceeds its control frame budget")
    argv = ("/usr/bin/python3", "/opt/openswarm/adapter_bootstrap.py",
            *(payload[offset:offset + 8192] for offset in range(0, len(payload), 8192)))
    return Episode(argv, (), recipe.timeout_seconds, recipe.output_bytes, recipe.pin.name, recipe.pin.version)
