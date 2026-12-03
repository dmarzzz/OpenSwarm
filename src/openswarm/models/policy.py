"""A deliberately narrow Responses API contract; no guest routing controls."""

from __future__ import annotations

import copy
import hashlib
import re
from dataclasses import asdict, dataclass

from ..journal import encode
from ..replay import _validate_json


@dataclass(frozen=True)
class ModelPolicy:
    alias: str
    served_models: tuple[str, ...]
    input_token_limit: int = 131072
    output_token_limit: int = 4096
    max_input_bytes: int = 65536
    max_response_bytes: int = 4 << 20

    def __post_init__(self):
        if not re.fullmatch(r"[a-zA-Z0-9_-]{1,80}", self.alias):
            raise ValueError("invalid model alias")
        if not self.served_models or len(self.served_models) > 16:
            raise ValueError("provide the exact allowed served model names")
        for name in self.served_models:
            if not isinstance(name, str) or not 1 <= len(name) <= 160:
                raise ValueError("invalid served model name")
        for name in ("input_token_limit",
                     "output_token_limit", "max_input_bytes", "max_response_bytes"):
            value = getattr(self, name)
            if type(value) is not int or not 1 <= value <= 1 << 30:
                raise ValueError(f"invalid {name}")
        if self.max_input_bytes > self.input_token_limit // 2:
            raise ValueError("input byte bound must leave room for model framing")
        if self.max_response_bytes > 16 << 20:
            raise ValueError("response byte cap exceeds 16 MiB")

    @property
    def digest(self):
        return hashlib.sha256(encode(asdict(self))).hexdigest()

    def prepare(self, body: dict) -> dict:
        if type(body) is not dict:
            raise ValueError("model request must be an object")
        _validate_json(body, max_nodes=32768, max_text_chars=self.max_input_bytes)
        if len(encode(body)) > self.max_input_bytes:
            raise ValueError("model request is too large")
        allowed = {"model", "input", "instructions", "stream", "max_output_tokens",
                   "tools", "tool_choice", "store", "reasoning", "include", "text",
                   "parallel_tool_calls", "prompt_cache_key", "client_metadata"}
        if body.keys() - allowed:
            raise ValueError("unsupported model request fields")
        if body.get("model", self.alias) != self.alias:
            raise ValueError("model is not allowed")
        if body.get("store", False) is not False:
            raise ValueError("stored responses are disabled")
        if type(body.get("stream", False)) is not bool:
            raise ValueError("stream must be boolean")
        if body.get("parallel_tool_calls", False) is not False:
            raise ValueError("parallel provider tools are disabled")
        reasoning = body.get("reasoning", {"effort": "low"})
        if (type(reasoning) is not dict or reasoning.keys() - {"effort", "context"}
                or reasoning.get("effort") != "low"
                or reasoning.get("context", "all_turns") != "all_turns"):
            raise ValueError("only the configured low reasoning effort is allowed")
        if body.get("include", []) not in ([], ["reasoning.encrypted_content"]):
            raise ValueError("unsupported response includes")
        text = body.get("text", {"verbosity": "low"})
        if (type(text) is not dict or text.keys() - {"verbosity"}
                or text.get("verbosity") != "low"):
            raise ValueError("unsupported text controls")
        if ("prompt_cache_key" in body and not isinstance(body["prompt_cache_key"], str)
                or "client_metadata" in body and type(body["client_metadata"]) is not dict):
            raise ValueError("invalid client annotations")
        maximum = body.get("max_output_tokens", self.output_token_limit)
        if type(maximum) is not int or not 1 <= maximum <= self.output_token_limit:
            raise ValueError("output token limit is invalid")
        if "instructions" in body and not isinstance(body["instructions"], str):
            raise ValueError("instructions must be inline text")
        value = body.get("input")
        if isinstance(value, str):
            pass
        elif type(value) is list and 1 <= len(value) <= 256:
            for item in value:
                self._input_item(item)
        else:
            raise ValueError("input must be inline text or messages")
        self._tools(body.get("tools", []))
        if body.get("tool_choice", "auto") not in ("auto", "none"):
            raise ValueError("unsupported tool choice")
        result = copy.deepcopy(body)
        # Neither a claimed client identity nor shared cache identity crosses the edge.
        result.pop("client_metadata", None)
        result.pop("prompt_cache_key", None)
        result.update(model=self.alias, store=False, max_output_tokens=maximum)
        return result

    @staticmethod
    def _tools(tools, *, nested=False):
        if type(tools) is not list or len(tools) > 32:
            raise ValueError("invalid function tools")
        for tool in tools:
            if type(tool) is dict and tool.get("type") == "tool_search" and not nested:
                if (tool.keys() - {"type", "execution", "description", "parameters"}
                        or tool.get("execution") != "client"
                        or not isinstance(tool.get("description", ""), str)
                        or type(tool.get("parameters")) is not dict):
                    raise ValueError("only inline client-executed tool discovery is allowed")
                continue
            if type(tool) is dict and tool.get("type") == "namespace" and not nested:
                if (tool.keys() - {"type", "name", "description", "tools"}
                        or not isinstance(tool.get("name"), str)
                        or not re.fullmatch(r"[a-zA-Z0-9_-]{1,64}", tool["name"])
                        or not isinstance(tool.get("description", ""), str)):
                    raise ValueError("invalid function namespace")
                ModelPolicy._tools(tool.get("tools"), nested=True)
                continue
            if type(tool) is dict and tool.get("type") == "custom":
                if (tool.keys() - {"type", "name", "description", "format", "defer_loading"}
                        or type(tool.get("defer_loading", False)) is not bool
                        or not isinstance(tool.get("name"), str)
                        or not re.fullmatch(r"[a-zA-Z0-9_-]{1,64}", tool["name"])
                        or not isinstance(tool.get("description", ""), str)):
                    raise ValueError("invalid inline custom tool")
                fmt = tool.get("format")
                if (type(fmt) is not dict or fmt.keys() != {"type", "syntax", "definition"}
                        or fmt["type"] != "grammar" or fmt["syntax"] not in ("lark", "regex")
                        or not isinstance(fmt["definition"], str)
                        or len(fmt["definition"].encode()) > 8192):
                    raise ValueError("custom tool must use a bounded inline grammar")
                continue
            if (type(tool) is not dict or tool.get("type") != "function"
                    or tool.keys() - {"type", "name", "description", "parameters", "strict", "defer_loading"}
                    or type(tool.get("defer_loading", False)) is not bool
                    or not isinstance(tool.get("name"), str)
                    or not re.fullmatch(r"[a-zA-Z0-9_-]{1,64}", tool["name"])
                    or type(tool.get("parameters", {})) is not dict
                    or not isinstance(tool.get("description", ""), str)
                    or type(tool.get("strict", False)) is not bool):
                raise ValueError("only bounded function tools are allowed")

    @staticmethod
    def _input_item(item):
        if type(item) is not dict:
            raise ValueError("invalid input item")
        item = item.copy()
        if "id" in item and (not isinstance(item["id"], str) or len(item["id"]) > 160):
            raise ValueError("invalid inline item ID")
        if item.get("status", "completed") not in ("completed", "incomplete", "in_progress"):
            raise ValueError("invalid inline item status")
        item.pop("id", None)
        item.pop("status", None)
        kind = item.get("type", "message")
        if kind == "additional_tools":
            if (item.keys() - {"type", "role", "tools"}
                    or item.get("role") not in ("system", "developer")):
                raise ValueError("invalid inline tool declarations")
            ModelPolicy._tools(item.get("tools"))
        elif kind == "reasoning":
            if (item.keys() - {"type", "id", "summary", "encrypted_content", "status"}
                    or not isinstance(item.get("encrypted_content"), str)
                    or not item["encrypted_content"]
                    or not isinstance(item.get("id", ""), str)
                    or item.get("status", "completed") not in ("completed", "incomplete")):
                raise ValueError("reasoning must carry bounded inline encrypted content")
            summary = item.get("summary", [])
            if type(summary) is not list or len(summary) > 64:
                raise ValueError("invalid reasoning summary")
            for part in summary:
                if (type(part) is not dict or part.keys() != {"type", "text"}
                        or part["type"] != "summary_text" or not isinstance(part["text"], str)):
                    raise ValueError("reasoning summary must be inline text")
        elif kind in ("function_call_output", "custom_tool_call_output"):
            if (item.keys() - {"type", "call_id", "output", "name"}
                    or not isinstance(item.get("call_id"), str)
                    or not isinstance(item.get("name", ""), str)):
                raise ValueError("invalid inline function output")
            output = item.get("output")
            if not isinstance(output, str):
                if type(output) is not list or not 1 <= len(output) <= 64 or any(
                    type(part) is not dict or part.keys() != {"type", "text"}
                    or part["type"] != "input_text" or not isinstance(part["text"], str)
                    for part in output
                ):
                    raise ValueError("function outputs must contain bounded inline text")
        elif kind in ("tool_search_call", "tool_search_output"):
            field = "arguments" if kind == "tool_search_call" else "tools"
            if (item.keys() - {"type", "call_id", "execution", field}
                    or not isinstance(item.get("call_id"), str)
                    or item.get("execution") != "client"):
                raise ValueError("tool discovery must be executed by the client")
            if kind == "tool_search_call":
                if type(item.get("arguments")) is not dict:
                    raise ValueError("invalid client tool discovery arguments")
            else:
                ModelPolicy._tools(item.get("tools"))
        elif kind in ("function_call", "custom_tool_call"):
            args = "arguments" if kind == "function_call" else "input"
            if (item.keys() - {"type", "call_id", "name", args, "namespace"}
                    or any(not isinstance(item.get(k), str)
                           for k in ("call_id", "name", args))
                    or not isinstance(item.get("namespace", ""), str)):
                raise ValueError("invalid function call")
        elif kind == "message":
            if (item.keys() - {"type", "role", "content", "phase"}
                    or item.get("phase", "final_answer") not in ("analysis", "commentary", "final_answer")
                    or item.get("role") not in ("user", "assistant", "system", "developer")):
                raise ValueError("invalid message")
            content = item.get("content")
            if isinstance(content, str):
                return
            if type(content) is not list or not 1 <= len(content) <= 64:
                raise ValueError("message content must be inline text")
            for part in content:
                if (type(part) is not dict or part.keys() != {"type", "text"}
                        or part["type"] not in ("input_text", "output_text")
                        or not isinstance(part["text"], str)):
                    raise ValueError("remote, file, image and audio inputs are disabled")
        else:
            raise ValueError("unsupported input item")

    def usage(self, response: dict, max_output: int):
        if response.get("error") is not None:
            raise ValueError("provider returned an error payload")
        if response.get("model") not in self.served_models:
            raise ValueError("unsupported served model")
        usage = response.get("usage")
        if not isinstance(usage, dict):
            raise ValueError("provider usage is missing")
        counts = {name: usage.get(name) for name in ("input_tokens", "output_tokens")}
        if any(type(n) is not int or not 0 <= n <= 1 << 30 for n in counts.values()):
            raise ValueError("invalid provider usage")
        bounded = (counts["input_tokens"] <= self.input_token_limit
                   and counts["output_tokens"] <= max_output)
        return counts, bounded
