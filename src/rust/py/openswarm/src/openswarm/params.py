"""Bounded declarative world parameters, shared as data with the Rust planner.

Validation returns effective values for display. Callers must retain the original
overrides: presence itself enables some historical world's optional features.
No world module is imported to discover a schema.
"""

from __future__ import annotations

import json
import math
from copy import deepcopy
from pathlib import Path
from typing import Any, TypeGuard, cast

SCHEMA = "openswarm.world-params.v1"
MAX_SCHEMA_BYTES = 65536
_CATALOG = json.loads(Path(__file__).with_name("param_schemas.json").read_text())
_NODE_KEYS = {
    "type",
    "default",
    "doc",
    "min",
    "max",
    "nullable",
    "values",
    "items",
    "minItems",
    "maxItems",
    "unique",
    "maxLength",
    "charset",
    "properties",
}


def _distance(a: str, b: str) -> int:
    row = list(range(len(b) + 1))
    for i, left in enumerate(a, 1):
        nxt = [i]
        for j, right in enumerate(b, 1):
            nxt.append(min(nxt[-1] + 1, row[j] + 1, row[j - 1] + (left != right)))
        row = nxt
    return row[-1]


def _unknown(key: str, known: dict[str, Any], path: str) -> ValueError:
    matches = sorted((_distance(key[:64], other), other) for other in known)
    hint = f"; did you mean {matches[0][1]!r}?" if matches and matches[0][0] <= 2 else ""
    return ValueError(f"{path}.{key[:64]}: unknown parameter{hint}")


def _number(value: Any) -> TypeGuard[int | float]:
    try:
        return type(value) in (int, float) and math.isfinite(value)
    except OverflowError:
        return False


def _json_equal(left: Any, right: Any) -> bool:
    """JSON equality matching serde_json: booleans, integer and float values stay distinct."""
    if type(left) is not type(right):
        return False
    if type(left) is dict:
        return left.keys() == right.keys() and all(_json_equal(value, right[key]) for key, value in left.items())
    if type(left) is list:
        return len(left) == len(right) and all(_json_equal(a, b) for a, b in zip(left, right, strict=False))
    return left == right


def _check_node(node: Any, path: str, depth: int) -> None:
    kinds = {
        "int": {"min", "max"},
        "number": {"min", "max"},
        "bool": set(),
        "enum": {"values"},
        "string": {"maxLength", "charset"},
        "seed": {"maxLength", "charset"},
        "array": {"items", "minItems", "maxItems", "unique"},
        "tuple": {"items"},
        "object": {"properties"},
    }
    if depth > 8 or type(node) is not dict or type(node.get("type")) is not str or node["type"] not in kinds:
        raise ValueError(f"{path}: unsupported or excessively nested parameter schema")
    kind = node["type"]
    if set(node) - ({"type", "default", "doc", "nullable"} | kinds[kind]):
        raise ValueError(f"{path}: unknown parameter schema field")
    if (
        type(node.get("nullable", False)) is not bool
        or type(node.get("doc", "")) is not str
        or len(node.get("doc", "").encode()) > 512
    ):
        raise ValueError(f"{path}: invalid nullable/documentation")
    if kind in ("int", "number"):
        if not _number(node.get("min")) or not _number(node.get("max")) or node["min"] > node["max"]:
            raise ValueError(f"{path}: numeric schema needs finite min <= max")
        if kind == "int" and any(type(node[k]) is not int or not -(2**63) <= node[k] < 2**64 for k in ("min", "max")):
            raise ValueError(f"{path}: integer bounds must fit i64/u64")
    elif kind == "enum":
        choices = node.get("values")
        if (
            type(choices) is not list
            or not 1 <= len(choices) <= 64
            or any(type(v) is not str or len(v.encode()) > 256 for v in choices)
        ):
            raise ValueError(f"{path}: enum needs 1..64 bounded strings")
    elif kind in ("string", "seed"):
        maximum = node.get("maxLength")
        if (
            type(maximum) is not int
            or not 0 <= maximum <= 4096
            or node.get("charset", "ascii") not in ("ascii", "identifier")
        ):
            raise ValueError(f"{path}: string needs bounded maxLength and known charset")
    elif kind == "array":
        lo, hi = node.get("minItems", 0), node.get("maxItems")
        if (
            type(lo) is not int
            or type(hi) is not int
            or not 0 <= lo <= hi <= 4096
            or type(node.get("unique", False)) is not bool
        ):
            raise ValueError(f"{path}: array needs bounded minItems/maxItems and boolean unique")
        _check_node(node.get("items"), path, depth + 1)
    elif kind == "tuple":
        items = node.get("items")
        if type(items) is not list or len(items) > 16:
            raise ValueError(f"{path}: tuple needs at most 16 items")
        for child in items:
            _check_node(child, path, depth + 1)
    elif kind == "object":
        _check_fields(node.get("properties"), path, depth + 1)


def _check_fields(fields: Any, path: str, depth: int) -> None:
    if type(fields) is not dict or len(fields) > 64:
        raise ValueError(f"{path}: expected at most 64 parameter declarations")
    for key, node in fields.items():
        if (
            type(key) is not str
            or not 1 <= len(key) <= 64
            or not all(c.isascii() and (c.isalnum() or c == "_") for c in key)
            or type(node) is not dict
            or "default" not in node
        ):
            raise ValueError(f"{path}: parameter schema needs named fields with defaults")
        _check_node(node, f"{path}.{key}", depth)


def _node(node: Any, value: Any, path: str, depth: int = 0) -> Any:
    if depth > 8 or type(node) is not dict or set(node) - _NODE_KEYS:
        raise ValueError(f"{path}: invalid or excessively nested parameter schema")
    kind = node.get("type")
    if kind not in ("int", "number", "bool", "string", "enum", "array", "tuple", "object", "seed"):
        raise ValueError(f"{path}: unsupported parameter type")
    if type(node.get("nullable", False)) is not bool:
        raise ValueError(f"{path}: nullable must be boolean")
    if value is None and node.get("nullable", False):
        return None
    if kind in ("int", "number"):
        lo, hi = node.get("min"), node.get("max")
        if not _number(lo) or not _number(hi) or lo > hi:
            raise ValueError(f"{path}: numeric schema needs finite min <= max")
        if (kind == "int" and type(value) is not int) or not _number(value):
            raise ValueError(f"{path}: expected {kind}")
        if not lo <= value <= hi:
            raise ValueError(f"{path}: expected {lo} <= value <= {hi}")
    elif kind == "bool":
        if type(value) is not bool:
            raise ValueError(f"{path}: expected bool")
    elif kind == "enum":
        choices = node.get("values")
        if type(choices) is not list or not 1 <= len(choices) <= 64 or any(type(v) is not str for v in choices):
            raise ValueError(f"{path}: enum needs 1..64 string values")
        if type(value) is not str or value not in choices:
            raise ValueError(f"{path}: expected one of {', '.join(choices)}")
    elif kind in ("string", "seed"):
        if kind == "seed" and type(value) is int and -(2**63) <= value < 2**63:
            return value
        maximum = node.get("maxLength")
        charset = node.get("charset", "ascii")
        if type(maximum) is not int or not 0 <= maximum <= 4096 or charset not in ("ascii", "identifier"):
            raise ValueError(f"{path}: string needs bounded maxLength and known charset")
        if type(value) is not str or len(value.encode("utf-8")) > maximum:
            raise ValueError(f"{path}: expected string of at most {maximum} bytes")
        if any(ord(c) < 32 or ord(c) > 126 for c in value) or (
            charset == "identifier" and any(not (c.isascii() and (c.isalnum() or c in "._-")) for c in value)
        ):
            raise ValueError(f"{path}: expected {charset} characters")
    elif kind in ("array", "tuple"):
        if type(value) is not list:
            raise ValueError(f"{path}: expected array")
        items = node.get("items")
        if kind == "tuple":
            if type(items) is not list or len(items) > 16 or len(value) != len(items):
                raise ValueError(f"{path}: wrong tuple length")
            return [_node(n, v, f"{path}[{i}]", depth + 1) for i, (n, v) in enumerate(zip(items, value, strict=True))]
        lo, hi = node.get("minItems", 0), node.get("maxItems")
        if type(lo) is not int or type(hi) is not int or not 0 <= lo <= hi <= 4096:
            raise ValueError(f"{path}: array needs bounded minItems/maxItems")
        if not lo <= len(value) <= hi:
            raise ValueError(f"{path}: expected {lo}..{hi} items")
        result = [_node(items, v, f"{path}[{i}]", depth + 1) for i, v in enumerate(value)]
        if node.get("unique", False) and any(
            _json_equal(v, previous) for i, v in enumerate(result) for previous in result[:i]
        ):
            raise ValueError(f"{path}: items must be unique")
        return result
    elif kind == "object":
        return _fields(node.get("properties"), value, path, depth + 1)
    return deepcopy(value)


def _fields(fields: Any, requested: Any, path: str, depth: int = 0) -> dict[str, Any]:
    _check_fields(fields, path, depth)
    if type(fields) is not dict or len(fields) > 64 or type(requested) is not dict:
        raise ValueError(f"{path}: expected bounded parameter object")
    for key in requested:
        if type(key) is not str or key not in fields:
            raise _unknown(str(key), fields, path)
    result = {}
    for key, node in fields.items():
        if type(key) is not str or not 1 <= len(key) <= 64 or type(node) is not dict or "default" not in node:
            raise ValueError(f"{path}: parameter schema needs named fields with defaults")
        if type(node.get("doc", "")) is not str or len(node.get("doc", "")) > 512:
            raise ValueError(f"{path}.{key}: invalid documentation")
        _node(node, node["default"], f"{path}.{key}", depth)
        result[key] = _node(node, requested.get(key, node["default"]), f"{path}.{key}", depth)
    return result


def _constraints(rules: Any, values: dict[str, Any], agents: int) -> None:
    if type(rules) is not list or len(rules) > 64:
        raise ValueError("world.params: constraints must be a bounded list")
    for rule in rules:
        if type(rule) is not dict:
            raise ValueError("world.params: invalid constraint")
        op = rule.get("op")
        keys = {
            "lte": {"op", "left", "right"},
            "lt": {"op", "left", "right"},
            "multiple_of": {"op", "left", "right"},
            "increasing": {"op", "param", "first"},
            "agent": {"op", "param"},
            "requires_agents": {"op", "param", "equals", "min"},
            "tuple_index_lt": {"op", "param", "index", "right"},
            "mapnet_graph": {"op"},
        }
        if type(op) is not str or op not in keys or set(rule) - keys[op] or (keys[op] - {"first"}) - set(rule):
            raise ValueError("world.params: unsupported constraint shape")
        for field in ("left", "right", "param"):
            if field in rule and (type(rule[field]) is not str or rule[field] not in values):
                raise ValueError("world.params: constraint names an unknown parameter")
        if (
            "index" in rule
            and (type(rule["index"]) is not int or not 0 <= rule["index"] <= 15)
            or "min" in rule
            and (type(rule["min"]) is not int or not 1 <= rule["min"] <= 1000)
            or "first" in rule
            and not _number(rule["first"])
        ):
            raise ValueError("world.params: invalid constraint operand")
        ok = False
        if op in ("lte", "lt", "multiple_of") and set(rule) == {"op", "left", "right"}:
            a, b = values.get(rule["left"]), values.get(rule["right"])
            if _number(a) and _number(b):
                ok = a <= b if op == "lte" else a < b if op == "lt" else b != 0 and a % b == 0
        elif op == "increasing" and set(rule) <= {"op", "param", "first"}:
            value = values.get(rule["param"])
            ok = (
                type(value) is list
                and all(_number(v) for v in value)
                and all(a < b for a, b in zip(value, value[1:], strict=False))
                and ("first" not in rule or bool(value) and value[0] == rule["first"])
            )
        elif op == "agent" and set(rule) == {"op", "param"}:
            value = values.get(rule["param"])
            ok = type(value) is str and (value == "" or value in {f"agent-{i}" for i in range(1, agents + 1)})
        elif op == "requires_agents" and set(rule) == {"op", "param", "equals", "min"}:
            ok = not _json_equal(values.get(rule["param"]), rule["equals"]) or agents >= rule["min"]
        elif op == "tuple_index_lt" and set(rule) == {"op", "param", "index", "right"}:
            value, bound = values.get(rule["param"]), values.get(rule["right"])
            ok = value is None or (
                type(value) is list
                and _number(bound)
                and all(_tuple_item_lt(row, rule["index"], bound) for row in value)
            )
        elif op == "mapnet_graph" and set(rule) == {"op"}:
            coordinates = tuple(values.get(key) for key in ("towns", "regions", "roads", "crossRoads"))
            if all(type(v) is int for v in coordinates):
                n, k, total, cross = cast(tuple[int, int, int, int], coordinates)
                if 2 <= k <= 10 and 20 <= n <= 200 and n % k == 0:
                    per = n // k
                    ok = (
                        k - 1 <= cross <= total
                        and n - k <= total - cross
                        and (total - cross) // k <= per * (per - 1) // 2
                        and cross <= k * (k - 1) // 2 * per * per
                    )
        else:
            raise ValueError(f"world.params: unsupported constraint {op!r}")
        if not ok:
            raise ValueError(f"world.params: constraint {op} failed ({json.dumps(rule, sort_keys=True)})")


def _tuple_item_lt(row: Any, index: int, bound: int | float) -> bool:
    if type(row) is not list or len(row) <= index:
        return False
    item = row[index]
    return _number(item) and item < bound


def validate_schema_params(schema: Any, requested: dict[str, Any], agents: int) -> dict[str, Any]:
    """Validate data only; return display defaults without changing the requested mapping."""
    if (
        type(schema) is not dict
        or len(json.dumps(schema, allow_nan=False, ensure_ascii=True, separators=(",", ":")).encode())
        > MAX_SCHEMA_BYTES
    ):
        raise ValueError("world.params: schema must be an object of at most 65536 canonical JSON bytes")
    if "api" in schema and (type(schema["api"]) is not int or schema["api"] != 2):
        raise ValueError("world.params: new typed launches require manifest api 2")
    effective = _fields(schema.get("params"), requested, "world.params")
    _constraints(schema.get("constraints", []), effective, agents)
    return effective


def validate_world_params(name: str, requested: dict[str, Any], agents: int) -> dict[str, Any]:
    """Validate a built-in registry key without importing its implementation."""
    schema = _CATALOG["worlds"].get(name)
    if schema is None:
        raise ValueError(f"world {name!r}: a custom world needs a typed manifest api 2")
    return validate_schema_params(schema, requested, agents)


def builtin_schema(name: str) -> dict[str, Any]:
    """Return an independent copy of a built-in declaration."""
    if name not in _CATALOG["worlds"]:
        raise ValueError(f"unknown built-in world {name!r}")
    return deepcopy(_CATALOG["worlds"][name])


def world_defaults(name: str) -> tuple[dict[str, Any], dict[str, Any]]:
    """Built-in action and channel defaults, before the engine's defaults and spec overrides."""
    schema = builtin_schema(name)
    return schema["budget"], schema["channels"]
