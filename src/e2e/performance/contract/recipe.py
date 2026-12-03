"""Review the fixed guest descriptor and reconstruct expected requests for evidence checks.

The Rust guest owns the recipe. This consumer compares its actual --describe output
with a frozen review fixture; neither fixture equality nor a hash proves which binary
ran. The native launch owner must bind executable/image/argv provenance separately.
"""

import json
from pathlib import Path

REFERENCE = Path(__file__).with_name("fixtures") / "echo-describe.json"


class RecipeError(ValueError):
    """Bounded descriptor error, never arbitrary supplied JSON."""


def canonical(value):
    return json.dumps(value, sort_keys=True, separators=(",", ":"), ensure_ascii=True).encode("ascii")


def _pairs(items):
    result = {}
    for key, value in items:
        if key in result:
            raise RecipeError("RECIPE_DUPLICATE_KEY")
        result[key] = value
    return result


def descriptor_bytes(raw):
    """Validate actual --describe bytes; return canonical bytes for settings_sha256.

    Raw CLI output may include its final newline. NativeBudget requires the returned
    canonical form, preventing multiple byte spellings of the same admission input.
    The fixed 64 KiB limit precedes JSON parsing; recursion and invalid numbers reject.
    """
    if type(raw) is not bytes or not 1 <= len(raw) <= 65536:
        raise RecipeError("RECIPE_BYTE_LIMIT")
    try:
        value = json.loads(raw, object_pairs_hook=_pairs)
        checked = canonical(value)
    except (ValueError, UnicodeError, RecursionError, OverflowError):
        raise RecipeError("RECIPE_JSON_INVALID") from None
    expected = canonical(json.loads(REFERENCE.read_bytes()))
    if checked != expected:
        raise RecipeError("RECIPE_DESCRIPTOR_MISMATCH")
    return checked


def expected_request(model, agent, episode, index, retry):
    """Expected post-gateway JSON for this fixed recipe; not a request sender."""
    recipe = json.loads(REFERENCE.read_bytes())["modelRecipe"]
    if (type(model) is not str or not 1 <= len(model.encode()) <= 128
            or any(ord(c) < 32 or 127 <= ord(c) <= 159 for c in model)
            or type(agent) is not int or not 1 <= agent <= 100
            or type(episode) is not int or not 1 <= episode <= 3
            or type(index) is not int or not 1 <= index <= 10
            or type(retry) is not int or not 0 <= retry <= 11):
        raise RecipeError("RECIPE_IDENTITY_INVALID")
    fields = {"agent": f"agent-{agent}", "episode": str(episode), "decision": str(index),
              "index": str(index), "retry": str(retry)}
    body = recipe["settings"]
    body.update(model=model, input=recipe["inputTemplate"].format(**fields),
                metadata={k: v.format(**fields) for k, v in recipe["metadata"].items()})
    return body
