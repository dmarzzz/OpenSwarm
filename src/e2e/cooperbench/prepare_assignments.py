"""Render the pinned paper-era cooperation prompt for an OpenSwarm pair.

The paper-bindings policy changes tool, inbox, identity and workspace bindings.
The conditional-v1 policy adds the same capability condition to both paired
arms. No external plan is provided. Neither recovers the paper's original
experiment revision or undocumented no-communication ablation prompt.
"""

from __future__ import annotations

import argparse
import hashlib
import json
import re
from pathlib import Path


TEMPLATE_SHA256 = "a35f222dab62d35cffa04337b2ac23e7c5463f63b8b95b09312eca4f1132ec18"
CONDITIONAL = """**COMMUNICATION CAPABILITY**:
All instructions below about sending messages or coordinating with the other agent
apply only when send_message is listed among the available tools. When it is absent,
implement the assigned feature independently using the local repository. No
inter-agent communication is available; do not attempt alternative channels.
The separate-branch merge scenario and implementation requirements still apply.

"""


def sha(data):
    return hashlib.sha256(data).hexdigest()


def prepare(
    template: Path,
    features: list[Path],
    output: Path,
    policy="paper-bindings",
    communication=True,
):
    if policy not in {"paper-bindings", "conditional-v1"} or type(communication) is not bool:
        raise ValueError("recognized prompt policy and boolean communication required")
    if not communication and policy != "conditional-v1":
        raise ValueError("disabled communication requires the conditional prompt policy")
    if output.exists():
        raise ValueError("retain previous assignment versions")
    raw = template.read_bytes()
    if sha(raw) != TEMPLATE_SHA256 or len(features) != 2:
        raise ValueError("requires the pinned cooperation template and two features")
    assignments = {}
    for index, path in enumerate(features, 1):
        text = raw.decode()
        values = {
            "agent_id": f"agent-{index}",
            "feature_description": path.read_text(),
            "plan": "",
            "workspace": "/work/repo",
        }
        for name in values:
            placeholder = "{{ " + name + " }}"
            if text.count(placeholder) != 1:
                raise ValueError("template placeholders differ from the pinned contract")
        text = text.replace("MCP tools", "the available tool")
        text = text.replace("openhands_comm_send", "send_message")
        text = text.replace("[Inter-agent message]", "Messages from the other agent:")
        # Bind only template placeholders. Feature text is literal benchmark
        # input, even when it contains template syntax or tool names.
        text = re.sub(
            r"{{ (agent_id|feature_description|plan|workspace) }}",
            lambda match: values[match[1]],
            text,
        )
        text += "\nEach message is limited to 1000 characters.\n"
        if policy == "conditional-v1":
            text = CONDITIONAL + text
        assignments[f"agent-{index}"] = {
            "description": text,
            "communication": communication,
            "peer": f"agent-{3 - index}",
        }
    output.mkdir(parents=True)
    (output / "assignments.json").write_text(json.dumps(assignments, indent=2) + "\n")
    receipt = {
        "schema": "cooperbench-prompt-bindings/2",
        "policy": policy,
        "communication": communication,
        "scope": __doc__,
        "producer_sha256": sha(Path(__file__).read_bytes()),
        "template": str(template),
        "template_sha256": sha(raw),
        "features": [{"path": str(p), "sha256": sha(p.read_bytes())} for p in features],
        "assignments_sha256": sha((output / "assignments.json").read_bytes()),
        "bindings": {
            "tool": "openhands_comm_send -> send_message",
            "inbox_label": "[Inter-agent message] -> Messages from the other agent:",
            "workspace": "/work/repo",
            "identities": ["agent-1", "agent-2"],
            "plan": "empty; no separately generated implementation plan",
            "additional_message_bound": 1000,
        },
    }
    (output / "receipt.json").write_text(json.dumps(receipt, indent=2) + "\n")
    return receipt


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--template", type=Path, required=True)
    parser.add_argument("--feature", type=Path, action="append", required=True)
    parser.add_argument("--output", type=Path, required=True)
    parser.add_argument(
        "--prompt-policy", choices=("paper-bindings", "conditional-v1"), default="paper-bindings"
    )
    parser.add_argument("--no-communication", action="store_true")
    args = parser.parse_args()
    print(
        json.dumps(
            prepare(
                args.template,
                args.feature,
                args.output,
                args.prompt_policy,
                not args.no_communication,
            ),
            indent=2,
        )
    )


if __name__ == "__main__":
    main()
