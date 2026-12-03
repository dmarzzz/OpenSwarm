"""The controller's side of the archive contract `openswarm.archive/1` for host runs
(src/docs/specs/ARCHIVE_CONTRACT.md): register a host at `up`, ask an upload grant at the plan, announce a run,
run the push on the host after the export, ask the teardown gate at `down` and fall back to the blob store when
the service is unreachable. Standard library only (urllib), so the host workflow needs nothing new.

Nothing here fails a run: every call is retried with the contract's backoff and reported; the gate is what catches a
missing bundle. The token is read from the environment variable the spec names and never printed or written.
"""
from __future__ import annotations

import hashlib
import json
import math
import os
import re
import socket
import threading
import time
import urllib.error
import urllib.request
from datetime import datetime, timezone

from .core import Refusal

ATTEMPTS = 5
REQUEST_TIMEOUT_S = 30
MAX_REPLY = 1 << 20  # the largest JSON reply read; a longer one is an error, never buffered whole
GET_TIMEOUT_S = 600  # the store fallback's whole GET of one object
DIGEST_RE = re.compile(r"sha256:[0-9a-f]{64}")
GATE_WAIT_DEFAULT_S = 600
GATE_POLL_S = 15
LEASE_RE = re.compile(r"[^a-z0-9.-]")


def utc(unix_s: float) -> str:
    return datetime.fromtimestamp(int(unix_s), tz=timezone.utc).isoformat().replace("+00:00", "Z")


def parse_time(text: str) -> float | None:
    try:
        return datetime.fromisoformat(text.replace("Z", "+00:00")).timestamp()
    except (AttributeError, ValueError):
        return None


def lease_of_host(host: str) -> str:
    """The lease name of a host OpenSwarm did not create (`local`, `ssh`): its name, lowercased to [a-z0-9.-]."""
    name = host.split("@")[-1].lower() if host and host != "local" else socket.gethostname().lower()
    return (LEASE_RE.sub("-", name).strip("-.") or "local")[:63]


def ssh_address(host: str | None, port: int | None = 22) -> dict | None:
    """The host's SSH address for registration (ARCHIVE_CONTRACT.md §5.1): `{host, port}`, with this machine's
    hostname for `local`; None when there is no host to name."""
    name = socket.gethostname() if host == "local" else (host or "").split("@")[-1]
    if not name:
        return None
    return {"host": name, "port": int(port or 22)}


def duration_secs(duration_s) -> int | None:
    """The planned notice's `duration_secs` (§5.3): the world's `duration_s` rounded up to whole seconds."""
    try:
        value = float(duration_s)
    except (TypeError, ValueError):
        return None
    return math.ceil(value) if math.isfinite(value) and value >= 0 else None


def sha256_hex(data: bytes) -> str:
    return hashlib.sha256(data).hexdigest()


class Unreachable(Exception):
    """The service answered nothing usable: a transport failure or a 5xx after every attempt."""


class Archive:
    """One archive service, from the spec's `[archive]` and the token in the environment."""

    def __init__(self, url: str, token: str, gate: bool = True, bodies: bool = True, backoff_s: float = 1.0,
                 token_env: str = "OPENSWARM_ARCHIVE_TOKEN"):
        self.url = url.rstrip("/")
        self._token = token
        self.token_env = token_env  # the variable's name, kept in the run's record; never its value
        self.gate = gate
        self.bodies = bodies
        self.backoff_s = backoff_s
        self.log: list[str] = []

    def __repr__(self) -> str:  # never the token
        return f"Archive(url={self.url!r}, gate={self.gate}, bodies={self.bodies})"

    @classmethod
    def from_spec(cls, spec: dict, no_archive: bool = False) -> tuple[str, Archive | None]:
        """`("off", None)` without an enabled block; else the client and `"on"`, or `"opted-out"` with
        `no_archive`. Refuses when the token variable is unset: a configuration error, before anything is planned."""
        block = spec.get("archive") if isinstance(spec, dict) else None
        if not isinstance(block, dict) or not block.get("enabled"):
            return "off", None
        url = block.get("url")
        if not isinstance(url, str) or not url.startswith(("https://", "http://")):
            raise Refusal("bad-input", "[archive] enabled = true needs url = \"https://<archive>/v1\"")
        var = block.get("token_env", "OPENSWARM_ARCHIVE_TOKEN")
        token = (os.environ.get(var) or "").strip()
        if not token:
            raise Refusal("bad-input", f"[archive] enabled = true but {var} is not set: export the controller token in "
                                       "that variable, set archive.enabled = false, or pass --no-archive")
        client = cls(url, token, gate=block.get("gate", True) is not False, bodies=block.get("bodies", True) is not False,
                     token_env=var)
        return ("opted-out" if no_archive else "on"), client

    # ------------------------------------------------------------------ http
    def _once(self, method: str, url: str, body: dict | None, headers: dict) -> tuple[int, dict, dict]:
        data = None if body is None else (json.dumps(body) + "\n").encode()
        req = urllib.request.Request(url, data=data, method=method, headers=headers)
        try:
            with urllib.request.urlopen(req, timeout=REQUEST_TIMEOUT_S) as r:
                raw = r.read(MAX_REPLY + 1)
                if len(raw) > MAX_REPLY:
                    raise ValueError(f"reply longer than {MAX_REPLY} bytes")
                return r.status, dict(r.headers), (json.loads(raw) if raw.strip() else {})
        except urllib.error.HTTPError as e:
            raw = e.read(MAX_REPLY + 1)
            if len(raw) > MAX_REPLY:
                raw = b""
            try:
                parsed = json.loads(raw) if raw.strip() else {}
            except ValueError:
                parsed = {}
            return e.code, dict(e.headers or {}), parsed if isinstance(parsed, dict) else {}

    def _call(self, method: str, path: str, body: dict | None = None, headers: dict | None = None,
              auth: bool = True) -> tuple[int, dict]:
        """A JSON request, retried ATTEMPTS times on a transport failure or 5xx (backoff 1, 2, 4, 8, 16 x
        backoff_s); a 4xx returns at once. Raises Unreachable after the last attempt."""
        url = path if path.startswith("http") else f"{self.url}{path}"
        h = {"content-type": "application/json", "accept": "application/json", **(headers or {})}
        if auth:
            h["authorization"] = f"Bearer {self._token}"
        last = None
        for attempt in range(ATTEMPTS):
            if attempt:
                time.sleep(self.backoff_s * (1 << (attempt - 1)))
            try:
                status, _, reply = self._once(method, url, body, h)
            except (urllib.error.URLError, OSError, ValueError) as e:
                last = f"{url.split('?')[0]}: {e}"
                continue
            if status >= 500:
                last = f"{url.split('?')[0]}: HTTP {status}"
                continue
            return status, reply
        raise Unreachable(last or "no attempt")

    # ------------------------------------------------------------------ 5.1
    def register(self, target: str, lease: str, **details) -> int:
        body = {"target": target, "lease": lease, **{k: v for k, v in details.items() if v is not None}}
        status, _ = self._call("POST", "/hosts", body)
        if status not in (200, 201):
            raise Unreachable(f"register {target}/{lease}: HTTP {status}")
        return status

    def readdress(self, target: str, lease: str, address: dict) -> int:
        """§5.1: a registered host's new SSH address. 200 expected; 404 when the host was never registered."""
        status, _ = self._call("PATCH", f"/hosts/{target}/{lease}", {"address": address})
        if status not in (200, 404):
            raise Unreachable(f"readdress {target}/{lease}: HTTP {status}")
        return status

    def retire(self, target: str, lease: str) -> int:
        status, _ = self._call("PATCH", f"/hosts/{target}/{lease}", {"state": "gone"})
        return status

    # ------------------------------------------------------------------ 5.2
    def grant(self, target: str, lease: str, rid: str, expires_at: str) -> dict:
        status, reply = self._call("POST", "/uploads", {"target": target, "lease": lease, "rid": rid,
                                                       "expires_at": expires_at})
        if status != 201 or not isinstance(reply.get("url"), str) or not isinstance(reply.get("notice"), dict):
            raise Unreachable(f"grant for {rid}: HTTP {status} {reply.get('detail', '')}")
        return reply

    # ------------------------------------------------------------------ 5.3
    def planned(self, notice: dict, archive: bool = True) -> int:
        body = dict(notice, state="planned")
        if body.get("duration_secs") is None:  # optional (§5.3): absent rather than null when unknown
            body.pop("duration_secs", None)
        if not archive:
            body["archive"] = False
        status, _ = self._call("POST", "/runs", body)
        if status != 202:
            raise Unreachable(f"planned notice: HTTP {status}")
        return status

    # ------------------------------------------------------------------ 5.4
    def has(self, target: str, lease: str) -> dict:
        status, reply = self._call("GET", f"/archive/has?target={target}&lease={lease}")
        if status != 200:
            raise Unreachable(f"gate: HTTP {status}")
        return reply

    def head_object(self, verify: dict) -> tuple[int, dict]:
        """The grant's `verify` HEAD: `(status, headers)`; a transport failure is `(0, {})`."""
        try:
            status, headers, _ = self._once(verify.get("method", "HEAD"), verify["url"], None,
                                            dict(verify.get("headers") or {}))
            return status, {k.lower(): v for k, v in headers.items()}
        except (urllib.error.URLError, OSError, ValueError, KeyError):
            return 0, {}

    def get_object_sha256(self, verify: dict, size: int) -> str | None:
        """GET the object through the verify URL and hash it, reading at most `size` + 1 bytes within
        GET_TIMEOUT_S; None when the GET fails, is not `200`, runs out of time, or returns more than `size` bytes."""
        deadline = time.monotonic() + GET_TIMEOUT_S
        try:
            req = urllib.request.Request(verify["url"], method="GET", headers=dict(verify.get("headers") or {}))
            with urllib.request.urlopen(req, timeout=REQUEST_TIMEOUT_S) as r:
                if r.status != 200:
                    return None
                h, read = hashlib.sha256(), 0
                for chunk in iter(lambda: r.read(1 << 20), b""):
                    read += len(chunk)
                    if read > size or time.monotonic() > deadline:
                        return None
                    h.update(chunk)
                return f"sha256:{h.hexdigest()}"
        except (urllib.error.URLError, OSError, KeyError, ValueError):
            return None


class Background(threading.Thread):
    """Runs one archive call off the run's path, with the contract's retries already inside `fn`; the outcome is
    kept for the record and logged, never raised into the run."""

    def __init__(self, name: str, fn, archive: Archive):
        super().__init__(daemon=True, name=f"archive-{name}")
        self.fn, self.archive, self.what = fn, archive, name
        self.result = None
        self.error: str | None = None

    def run(self):
        try:
            self.result = self.fn()
            self.archive.log.append(f"{self.what}: ok")
        except Exception as e:  # information only: logged into the record, the gate catches the rest
            self.error = str(e)[:600]
            self.archive.log.append(f"{self.what}: failed: {self.error}")

    def wait(self, timeout_s: float):
        self.join(timeout_s)
        return self.result


def grant_file(grant: dict, rid: str, source_name: str, target: str, lease: str) -> dict:
    """The host-side `archive.json`: the grant as answered, with the run it is for (what `openswarm archive push`
    reads on the host)."""
    return {"schema": "openswarm.archive-grant/1", "rid": rid, "sourceName": source_name, "target": target,
            "lease": lease, "grant": grant}


def expected_runs(runs: list, target: str, lease: str) -> list:
    """The project's runs on this host key that should be archived: planned with archiving on. A run whose start
    was refused before it was announced (`announced: false`, #8 A13) never reached the service and is not expected;
    a record from before that field counts as announced."""
    return [r for r in runs if r.get("target") == target and r.get("lease") == lease and r.get("rid")
            and (r.get("archive") or {}).get("state") == "on"
            and (r.get("archive") or {}).get("announced") is not False]


def bare_etag(etag) -> str | None:
    """An ETag without its quotes or weak prefix: stores and HTTP stacks differ on whether they keep them."""
    if not isinstance(etag, str):
        return None
    etag = etag.strip()
    return (etag[2:] if etag.startswith("W/") else etag).strip('"')


def store_check(archive: Archive, run: dict) -> tuple[bool, str]:
    """ARCHIVE_CONTRACT.md §5.4's fallback for one run: HEAD the grant's verify URL from the state record and compare
    with push.json's size and ETag; GET and hash when they differ. `(stored, why)`."""
    a = run.get("archive") or {}
    grant, push = a.get("grant"), a.get("push")
    if not grant or not push or not isinstance(push.get("size"), int):
        return False, "no push receipt"
    # The notice's outcome is not the store's: a notice that failed because the service was down (the very case this
    # fallback is for) leaves a PUT that landed. Only a PUT that never succeeded is missing without asking: the push
    # writes `pushed_at` after the store accepted the bytes, and a too-large bundle is never PUT (§5.3).
    notice = push.get("notice")
    if not push.get("pushed_at") or (isinstance(notice, str) and notice.startswith("failed: too-large")):
        return False, f"the PUT never landed (push: {notice})"
    exp = parse_time(grant.get("expires_at") or "")
    if exp is not None and exp < time.time():
        return False, "the grant expired; the store cannot be asked"
    status, headers = archive.head_object(grant.get("verify") or {})
    if status == 404:
        return False, "the object is missing"
    if status != 200:
        return False, f"HEAD: {status or 'unreachable'}"
    size_ok = headers.get("content-length") == str(push["size"])
    etag_ok = not push.get("etag") or bare_etag(headers.get("etag")) == bare_etag(push["etag"])
    if size_ok and etag_ok:
        return True, "stored: size and ETag match the push"
    # step 2: only an equal digest proves a differing object; no digest to compare or no GET cannot decide (step 3)
    want = push.get("digest")
    if not isinstance(want, str) or not DIGEST_RE.fullmatch(want):
        return False, "the object differs and push.json has no sha256 digest to check it against"
    digest = archive.get_object_sha256(grant.get("verify") or {}, push["size"])
    if digest is None:
        return False, "the object differs and its GET failed; the store cannot prove it holds the push"
    if digest == want:
        return True, "stored: the object's sha256 matches the push"
    return False, f"the object differs (size {headers.get('content-length')} vs {push['size']}, etag {headers.get('etag')})"


def gate(archive: Archive, runs: list, target: str, lease: str, wait_s: float = GATE_WAIT_DEFAULT_S,
         poll_s: float = GATE_POLL_S, say=print, sleep=time.sleep) -> dict:
    """ARCHIVE_CONTRACT.md §5.4: whether `down` may destroy the host `target/lease`. Asks the service, waiting while
    `missing` still shrinks (at most `wait_s`); when it is unreachable, checks the store per expected run. The service
    is asked even when no run is expected here, and its `ok: false` always refuses: the local list never overrides a
    negative answer. `missing` holds the expected runs not secured and every rid the service names missing. Returns
    `{ok, expected, secured, missing, source, checks}`; nothing here destroys anything."""
    expected = expected_runs(runs, target, lease)
    rids = [r["rid"] for r in expected]
    out = {"ok": True, "expected": rids, "secured": [], "missing": [], "source": "service", "checks": {}}
    deadline = time.monotonic() + wait_s
    last_missing = None
    while True:
        try:
            reply = archive.has(target, lease)
        except Unreachable as e:
            out["source"] = f"store (service unreachable: {str(e)[:200]})"
            for r in expected:
                stored, why = store_check(archive, r)
                out["checks"][r["rid"]] = why
                (out["secured"] if stored else out["missing"]).append(r["rid"])
            out["ok"] = not out["missing"]
            say(f"archive gate: service unreachable; store: {len(out['secured'])} stored, {len(out['missing'])} missing")
            return out
        reply = reply if isinstance(reply, dict) else {}
        secured = {x for x in (reply.get("secured") or []) if isinstance(x, str)}
        told = [x for x in (reply.get("missing") or []) if isinstance(x, str)]
        missing = [rid for rid in rids if rid not in secured]
        missing += [rid for rid in told if rid not in missing]
        if reply.get("ok") is True and not missing:
            out.update(ok=True, secured=rids, missing=[])
            return out
        shrinking = last_missing is None or len(missing) < len(last_missing)
        if not (reply.get("ok") is False and missing and shrinking) or time.monotonic() >= deadline:
            out.update(ok=False, secured=[rid for rid in rids if rid in secured], missing=missing)
            if reply.get("ok") is not True:
                out["source"] = f"service (ok: {json.dumps(reply.get('ok'))})"
            return out
        say(f"archive gate: {len(missing)} run(s) of this host not yet secured; asking again in {poll_s:g} s")
        last_missing = missing
        sleep(poll_s)
