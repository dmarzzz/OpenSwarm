"""Three direct function-call rounds for Codex/pi native proxy diagnostics.

Fixed responses only: no host tools, execution, provider credentials or model.
The world journal and ledger independently establish actions and accounting.
"""
import json

CALL_LIMIT = 4
VIEW = "openswarm_direct_view"
ACTION = "openswarm_direct_action"


def _tool(body, suffix):
    tools = list(body.get("tools", []))
    for item in body["input"]:
        if isinstance(item, dict) and item.get("type") == "additional_tools":
            tools.extend(item.get("tools", []))
    found = []
    def visit(items, namespace=None, depth=0):
        if depth > 4:
            raise ValueError("mock direct tool namespace is too deep")
        for tool in items:
            if not isinstance(tool, dict):
                raise ValueError("invalid direct tool declaration")
            if tool.get("type") == "namespace":
                visit(tool.get("tools", []), tool.get("name"), depth + 1)
            elif tool.get("type") == "function" and isinstance(tool.get("name"), str) \
                    and tool["name"].endswith(suffix):
                found.append({"name": tool["name"], **({"namespace": namespace} if namespace else {})})
    visit(tools)
    if len(found) != 1:
        raise ValueError("mock direct scenario requires one unambiguous world function")
    return found[0]


def item_for(body):
    inputs = body.get("input")
    if not isinstance(inputs, list):
        raise ValueError("direct-market-v1 requires an inline transcript")
    outputs = {item.get("call_id") for item in inputs if isinstance(item, dict)
               and item.get("type") == "function_call_output"}
    if ACTION in outputs:
        if VIEW not in outputs:
            raise ValueError("direct action output appeared without its preceding view")
        return {"id": "msg_direct_finished", "type": "message", "status": "completed",
                "role": "assistant", "content": [{"type": "output_text",
                    "text": "Mock direct world sequence finished.", "annotations": []}]}
    action = VIEW in outputs
    return {"id": "fc_direct_action" if action else "fc_direct_view",
            "call_id": ACTION if action else VIEW, "type": "function_call", "status": "completed",
            **_tool(body, "world_act" if action else "world_view"),
            "arguments": json.dumps({"action": {"a": "order", "price": 30}} if action else {})}
