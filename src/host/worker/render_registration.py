#!/usr/bin/env python3
"""Fill src/native/registration.example.toml with one build's artifact paths and image pins.

    render_registration.py EXAMPLE PINS.json OUT.toml

PINS.json: {"artifacts": {name: absolute path}, "guest_launches_digest", "world_launches_digest",
"sdk_sha256", "python_sha256"} (64 lowercase hex each). A kit carries no world (src/docs/WORLD_DRIVES.md).
Only the [artifacts] table and those four pins change; roles, caps, limits and paths stay exactly as reviewed
in the example. The output is
the input to `openswarm native kit pack`, which re-validates it with the typed registration parser.
"""
import json
import re
import sys
from pathlib import Path

REQUIRED = ("openswarm", "lifecycle-helper", "witness", "kernel", "firecracker", "jailer", "ip",
            "guest-image", "world-image", "nanocodex")
HEX = re.compile(r"^[0-9a-f]{64}$")


def render(example: str, pins: dict) -> str:
    artifacts = pins["artifacts"]
    missing = [a for a in REQUIRED if a not in artifacts]
    if missing:
        raise ValueError(f"missing artifacts: {', '.join(missing)}")
    for name, path in artifacts.items():
        if not path.startswith("/") or '"' in path:
            raise ValueError(f"artifact {name} needs an absolute path")
    for key in ("guest_launches_digest", "world_launches_digest", "sdk_sha256", "python_sha256"):
        if not HEX.match(pins.get(key, "")):
            raise ValueError(f"{key} must be 64 lowercase hex characters")
    start = example.index("[artifacts]\n")
    end = example.index("\n[", start + 1)
    table = "[artifacts]\n" + "".join(f'{n} = "{artifacts[n]}"\n' for n in sorted(artifacts))
    text = example[:start] + table + example[end:]

    def put(section: str, key: str, value: str) -> None:
        nonlocal text
        pattern = re.compile(rf"(\[{re.escape(section)}\][^\[]*?\n{key} = )\"[^\"]*\"", re.S)
        text, count = pattern.subn(lambda m: f'{m.group(1)}"{value}"', text, count=1)
        if count != 1:
            raise ValueError(f"[{section}] {key} not found in the example")

    put("guest", "launches_digest", pins["guest_launches_digest"])
    put("guest", "sdk_sha256", pins["sdk_sha256"])
    put("guest", "python_sha256", pins["python_sha256"])
    put("world", "launches_digest", pins["world_launches_digest"])
    if "world_bundle" in pins or "world-bundle" in artifacts:
        raise ValueError("kits carry no world: the world drive is per run (src/docs/WORLD_DRIVES.md)")
    return text


if __name__ == "__main__":
    example, pins, out = sys.argv[1:4]
    rendered = render(Path(example).read_text(), json.loads(Path(pins).read_text()))
    with open(out, "x") as stream:
        stream.write(rendered)
