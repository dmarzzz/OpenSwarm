"""World bundles: the canonical document, its digest, and loading a world class from a verified bundle directory.

A bundle is one JSON document (`src/docs/RUST_WORLD_GUESTS.md` §3a, the legacy `openswarm.world-bundle.v1` format):

    {"schema": "openswarm.world-bundle.v1",
     "manifest": {"name": "my-world", "entry": "main:MyWorld", "api": 1},
     "files": {"main.py": "<source>", ...}}

Its identity is `bundle_digest(bytes)`: SHA-256 over the canonical bytes of the strictly parsed document, exactly as
`openswarm_proto::canonical` writes them (`json.dumps(v, sort_keys=True, separators=(",", ":"), ensure_ascii=True)`:
sorted keys at every level, no whitespace, non-ASCII escaped, floats in `repr` form, no trailing newline) and exactly
as the guest's `swarm-init` computes it before it starts the program. Strict means what `openswarm-json` means: one
object, no duplicate key at any level, nesting at most MAX_DEPTH, at most MAX_NODES values, finite numbers that fit a
Rust integer (`i64` or `u64`, as openswarm-json's visitor reads them; a bigger literal would become an `f64` there
and the canonical bytes would no longer agree, so it is refused), nothing after the document.

The guest mounts the registered drive, verifies `bundle.json` against the registered digest, copies the tree into a
root-owned read-only directory and runs `python3.12 -sPB -m openswarm.host --bundle DIR --entry ENTRY` (with
`PYTHONHASHSEED=0`) with that
directory as the working directory. `load_world(DIR, ENTRY)` then trusts nothing but the document and the directory:
the entry must equal the manifest's `entry` byte for byte, the sources are the document's `files` (a file of the same
name on disk must be a plain regular file inside DIR with the same bytes), a symlink anywhere at the top of DIR that
leaves DIR refuses the bundle, and `sys.path` gains DIR, last, and nothing else.
"""

from __future__ import annotations

import hashlib
import importlib.abc
import importlib.machinery
import importlib.util
import json
import os
import re
import stat
import sys
from dataclasses import dataclass
from pathlib import Path
from types import ModuleType
from typing import Any

from .params import validate_schema_params
from .world import World

SCHEMA = "openswarm.world-bundle.v1"
API = 1
MAX_BUNDLE = 512 << 10  # the document (ADR §3a)
MAX_BUNDLE_JSON = 1 << 20  # what the guest reads before it looks at the document (`world::MAX_BUNDLE_JSON`)
MAX_FILE = 64 << 10
MAX_FILES = 32
MAX_DEPTH = 64  # `openswarm_json::MAX_DEPTH`
MAX_NODES = 1_000_000  # `openswarm_json::MAX_NODES`
MAX_DIR_ENTRIES = 4096  # the top of DIR is scanned for escaping symlinks; a bigger tree is not a bundle
NAME = re.compile(r"[a-z][a-z0-9-]{2,39}\Z")
FILE = re.compile(r"[A-Za-z_][A-Za-z_0-9]{0,47}\.py\Z")
ENTRY = re.compile(r"[A-Za-z0-9:._-]{1,64}\Z")  # what the guest admits in `settings.entry`
ENTRY_PARTS = re.compile(r"([A-Za-z_][A-Za-z_0-9]{0,47}):([A-Za-z_][A-Za-z_0-9]{0,47})\Z")  # `module:Class`
BUNDLE_JSON = "bundle.json"
DOCUMENT_KEYS = frozenset({"schema", "manifest", "files"})
MANIFEST_KEYS = frozenset({"name", "entry", "api"})
INT_MIN = -(2**63)  # openswarm-json visits integers as i64 or u64; anything past them is refused here
INT_MAX = 2**64 - 1


class BundleError(ValueError):
    """The document, the directory or the entry is not a bundle this host runs."""


# --- the canonical document -------------------------------------------------------------------------------------------
def canonical(value: Any) -> bytes:
    """`openswarm_proto::canonical` of a JSON value: sorted keys, no spaces, ASCII escapes, floats as `repr`."""
    return json.dumps(value, sort_keys=True, separators=(",", ":"), ensure_ascii=True, allow_nan=False).encode("ascii")


def strict_loads(raw: bytes, *, max_bytes: int = MAX_BUNDLE_JSON) -> dict[str, Any]:
    """One strict JSON object from `raw`, as `openswarm_json::object` reads it; a fault raises BundleError."""
    if not isinstance(raw, bytes):
        raise BundleError("a document is bytes")
    if len(raw) > max_bytes:
        raise BundleError(f"{BUNDLE_JSON} of {len(raw)} bytes is over {max_bytes}")
    try:
        text = raw.decode("utf-8")
    except UnicodeDecodeError as exc:
        raise BundleError("not UTF-8") from exc

    def pairs(items: list[tuple[str, Any]]) -> dict[str, Any]:
        out: dict[str, Any] = {}
        for k, v in items:
            if k in out:
                raise BundleError(f'duplicate key "{k[:64]}"')
            out[k] = v
        return out

    def constant(name: str) -> Any:
        raise BundleError("a non-finite number")

    def number(s: str) -> float:
        f = float(s)
        if f != f or f in (float("inf"), float("-inf")):
            raise BundleError("a number out of range")
        return f

    try:
        value = json.loads(text, object_pairs_hook=pairs, parse_constant=constant, parse_float=number)
    except RecursionError as exc:
        raise BundleError(f"nesting over {MAX_DEPTH} levels") from exc
    except json.JSONDecodeError as exc:
        raise BundleError(f"not JSON: {exc.msg} at line {exc.lineno} column {exc.colno}") from exc
    if not isinstance(value, dict):
        raise BundleError("not a JSON object")
    nodes = 0
    pending: list[tuple[Any, int]] = [(value, 1)]
    while pending:
        item, depth = pending.pop()
        nodes += 1
        if nodes > MAX_NODES:
            raise BundleError(f"over {MAX_NODES} values")
        if isinstance(item, (dict, list)):  # containers count toward the depth, as the Rust visitor counts them
            if depth > MAX_DEPTH:
                raise BundleError(f"nesting over {MAX_DEPTH} levels")
            pending.extend((v, depth + 1) for v in (item.values() if isinstance(item, dict) else item))
        elif isinstance(item, int) and not isinstance(item, bool) and not INT_MIN <= item <= INT_MAX:
            raise BundleError("a number out of range")
    return value


def bundle_digest(raw: bytes) -> str:
    """The registered identity of a `bundle.json`: sha256 over the canonical bytes of its strictly parsed document,
    lowercase hex. Spacing and key order of `raw` do not matter; one byte of content does."""
    return hashlib.sha256(canonical(strict_loads(raw))).hexdigest()


# --- the parsed bundle ------------------------------------------------------------------------------------------------
@dataclass(frozen=True)
class Bundle:
    name: str
    entry: str  # `module:Class`
    files: dict[str, str]  # `<module>.py` -> source
    digest: str
    manifest: dict[str, Any]

    @property
    def module(self) -> str:
        return self.entry.partition(":")[0]

    @property
    def cls_name(self) -> str:
        return self.entry.partition(":")[2]


def validate_manifest(manifest: Any) -> None:
    """Check a sidecar/bundle envelope and declarations without importing its entry module."""
    if not isinstance(manifest, dict):
        raise BundleError("a manifest is an object")
    api = manifest.get("api")
    if type(api) is not int or api not in (1, 2):
        raise BundleError("manifest api must be 1 (historical) or 2 (typed)")
    if api == 1 and set(manifest) != MANIFEST_KEYS:
        raise BundleError("an api-1 manifest has exactly the keys name, entry, api")
    if api == 2:
        if set(manifest) - (MANIFEST_KEYS | {"params", "constraints"}) or not (MANIFEST_KEYS | {"params"}) <= set(
            manifest
        ):
            raise BundleError("an api-2 manifest has name, entry, api, params and optional constraints")
        try:
            validate_schema_params(manifest, {}, 1000)
        except ValueError as exc:
            raise BundleError(str(exc)) from exc
        pending = [manifest]
        while pending:
            value = pending.pop()
            if isinstance(value, dict):
                pending.extend(value.values())
            elif isinstance(value, list):
                pending.extend(value)
            elif type(value) is int and not -(2**63) <= value < 2**63:
                raise BundleError("typed manifest integers must fit i64")
    name, entry = manifest["name"], manifest["entry"]
    if not isinstance(name, str) or not NAME.fullmatch(name):
        raise BundleError("manifest name is [a-z][a-z0-9-]{2,39}")
    if not isinstance(entry, str) or not ENTRY.fullmatch(entry):
        raise BundleError("manifest entry is [A-Za-z0-9:._-]{1,64}")
    parts = ENTRY_PARTS.fullmatch(entry)
    if parts is None:
        raise BundleError("manifest entry is module:Class, a flat module and a class name")


def parse_bundle(raw: bytes) -> Bundle:
    """The document, checked against §3a: known keys only, bounded sizes, flat `.py` files, the entry among them."""
    value = strict_loads(raw, max_bytes=MAX_BUNDLE)
    if set(value) != DOCUMENT_KEYS:
        raise BundleError("a bundle has exactly the keys schema, manifest, files")
    if value["schema"] != SCHEMA:
        raise BundleError(f"unknown bundle schema (this host reads {SCHEMA})")
    manifest, files = value["manifest"], value["files"]
    validate_manifest(manifest)
    name, entry = manifest["name"], manifest["entry"]
    parts = ENTRY_PARTS.fullmatch(entry)
    assert parts is not None  # validate_manifest established the entry grammar
    if not isinstance(files, dict) or not 1 <= len(files) <= MAX_FILES:
        raise BundleError(f"files is an object of 1 to {MAX_FILES} sources")
    for fname, source in files.items():
        if not FILE.fullmatch(fname):
            raise BundleError(f"a file name is a flat [A-Za-z_][A-Za-z_0-9]{{0,47}}.py, not {fname[:64]!r}")
        if not isinstance(source, str) or "\x00" in source or len(source.encode("utf-8")) > MAX_FILE:
            raise BundleError(f"{fname}: a source is UTF-8 text of at most {MAX_FILE} bytes without NUL")
    if parts.group(1) + ".py" not in files:
        raise BundleError(f"the entry module {parts.group(1)}.py is not among the bundle's files")
    return Bundle(
        name=name,
        entry=entry,
        files=dict(files),
        digest=hashlib.sha256(canonical(value)).hexdigest(),
        manifest=dict(manifest),
    )


def pack_directory(directory: Path) -> bytes:
    """Pack a flat source directory and its typed manifest without executing any world code.

    New bundles require api 2. Historical api-1 documents remain readable via ``parse_bundle``.
    Every entry must be a single-link regular file, and every read is bounded.
    """
    if directory.is_symlink() or not directory.is_dir():
        raise BundleError("world sources must be a plain directory")
    files: dict[str, str] = {}
    manifest = None
    for path in sorted(directory.iterdir()):
        info = path.lstat()
        if not stat.S_ISREG(info.st_mode) or info.st_nlink != 1:
            raise BundleError("world sources must be plain regular files")
        if path.name != "manifest.json" and not FILE.fullmatch(path.name):
            raise BundleError("world sources are flat .py files and manifest.json only")
        with path.open("rb") as stream:
            raw = stream.read(MAX_FILE + 1)
        if len(raw) > MAX_FILE:
            raise BundleError("each source or manifest is at most 64 KiB")
        if path.name == "manifest.json":
            manifest = strict_loads(raw, max_bytes=MAX_FILE)
        else:
            files[path.name] = raw.decode("utf-8")
        if len(files) > MAX_FILES:
            raise BundleError("at most 32 source files")
    if manifest is None or type(manifest.get("api")) is not int or manifest["api"] != 2:
        raise BundleError("new bundles require manifest.json with api 2")
    packed = canonical({"schema": SCHEMA, "manifest": manifest, "files": files})
    parse_bundle(packed)
    return packed


# --- loading from a verified directory --------------------------------------------------------------------------------
class _BundleFinder(importlib.abc.MetaPathFinder, importlib.abc.Loader):
    """Serves exactly the bundle's modules from the document's sources; nothing else, nowhere else."""

    def __init__(self, bundle: Bundle, root: Path) -> None:
        self.sources = {n[: -len(".py")]: s for n, s in bundle.files.items()}
        self.root = root

    def find_spec(
        self, fullname: str, path: Any = None, target: ModuleType | None = None
    ) -> importlib.machinery.ModuleSpec | None:
        if fullname not in self.sources:
            return None
        return importlib.util.spec_from_loader(fullname, self, origin=str(self.root / f"{fullname}.py"))

    def create_module(self, spec: importlib.machinery.ModuleSpec) -> None:
        return None

    def exec_module(self, module: ModuleType) -> None:
        name = module.__name__
        origin = str(self.root / f"{name}.py")
        module.__file__ = origin
        code = compile(self.sources[name], origin, "exec", dont_inherit=True)
        exec(code, module.__dict__)  # noqa: S102  the bundle's own source, registered by digest


def _inside(path: Path, root: Path) -> bool:
    try:
        path.relative_to(root)
    except ValueError:
        return False
    return True


def check_directory(directory: Path, bundle: Bundle) -> Path:
    """The real directory, after: no top-level symlink leaves it; every bundle file that also exists on disk is a plain
    regular file inside it with the document's bytes. Returns the resolved directory."""
    if directory.is_symlink() or not directory.is_dir():
        raise BundleError(f"{directory} is not a directory")
    root = directory.resolve(strict=True)
    with os.scandir(root) as it:
        for n, entry in enumerate(it):
            if n >= MAX_DIR_ENTRIES:
                raise BundleError(f"{root} has over {MAX_DIR_ENTRIES} entries")
            if entry.is_symlink():
                target = Path(entry.path).resolve()
                if not _inside(target, root):
                    raise BundleError(f"{entry.name} is a symlink leaving the bundle directory")
    for fname, source in bundle.files.items():
        p = root / fname
        try:
            st = os.lstat(p)
        except FileNotFoundError:
            continue
        if not stat.S_ISREG(st.st_mode):
            raise BundleError(f"{fname} on disk is not a regular file")
        if not _inside(p.resolve(), root):
            raise BundleError(f"{fname} resolves outside the bundle directory")
        if st.st_size > MAX_FILE or p.read_bytes() != source.encode("utf-8"):
            raise BundleError(f"{fname} on disk differs from the bundle document")
    return root


def load_world(directory: str | os.PathLike[str], entry: str) -> type[World]:
    """The World subclass `entry` names in the bundle at `directory`, loaded from the bundle's own files only."""
    if not ENTRY.fullmatch(entry):
        raise BundleError("entry is [A-Za-z0-9:._-]{1,64}")
    d = Path(directory)
    doc = d / BUNDLE_JSON
    if doc.is_symlink() or not doc.is_file():
        raise BundleError(f"{doc} is missing")
    with open(doc, "rb") as f:
        raw = f.read(MAX_BUNDLE + 1)
    bundle = parse_bundle(raw)
    if bundle.entry != entry:
        raise BundleError(f"entry {entry!r} is not the bundle's {bundle.entry!r}")
    root = check_directory(d, bundle)
    for mod in bundle.files:
        if mod[: -len(".py")] in sys.modules:
            raise BundleError(f"the bundle module {mod[: -len('.py')]} shadows a loaded module")
    sys.meta_path.insert(0, _BundleFinder(bundle, root))
    sys.path.append(str(root))
    module = importlib.import_module(bundle.module)
    cls = getattr(module, bundle.cls_name, None)
    if not (isinstance(cls, type) and issubclass(cls, World) and cls is not World):
        raise BundleError(f"{bundle.entry} is not a World subclass")
    if bundle.manifest["api"] == 2:
        cls.parameter_schema = bundle.manifest
    return cls
