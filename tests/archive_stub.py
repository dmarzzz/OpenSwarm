"""A stand-in archive service for tests: the contract `openswarm.archive/1` (src/docs/specs/ARCHIVE_CONTRACT.md)
with a local-disk blob store, Python 3 standard library only.

    python3 tests/archive_stub.py --state DIR --token TOKEN [--port 0]

prints one JSON line, `{"url": "http://127.0.0.1:PORT/v1", "port": PORT}`, then serves until SIGTERM. It mirrors
what the real archiver answers on these routes (its contract test is the reference): POST /v1/hosts (201, then 200;
400 for a bad target, lease or address; an `address` is kept and echoed), PATCH /v1/hosts/<target>/<lease>
(`state: gone` or a new `address`, echoed; 200, 404), POST /v1/uploads (201 with the grant,
implicit host registration, the expiry capped at 6 h, 400 for a bad rid or a past expiry), POST /v1/runs (planned
202, repeated 202, `archive: false` and `duration_secs` echoed, 400 for a bad `duration_secs`; sealed 202, with a
partial bundle's optional `partial` and `failure_kind` and a backfill's `backfill` kept on the run, a repeat of a held rid and digest 409, another digest for a
secured run 409 naming the stored one; 400 for a bad digest, object key or state), GET /v1/archive/has (secured,
missing, ok, states; an unknown host key is two empty lists and ok). The grant's URLs point at this server's /blob/
routes, signed with an HMAC over the method, the key and the expiry and expiring with the grant: `url` is good for PUT
only, `verify.url` for HEAD and GET only (401 for any other use of either, 405 for any other method); the notice
credential is a signed host token scoped to the grant's rid, target and lease (403 elsewhere, 401 after expiry).

Only for tests. Verification is synchronous: a sealed notice compares the stored object with the notice's digest at
once, so the gate answers right after the notice. Admin routes, no auth, loopback only: POST /admin/api {"up": bool}
makes every /v1 route answer 503 (the blob routes stay up, the "service unreachable" case); GET /admin/requests lists
every request served; GET /admin/state dumps hosts and runs.
"""
from __future__ import annotations

import argparse
import base64
import hashlib
import hmac
import json
import re
import secrets
import sys
import threading
import time
from datetime import datetime, timedelta, timezone
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
from urllib.parse import parse_qs, urlsplit

RID = re.compile(r"^(?:[0-7][0-9A-HJKMNP-TV-Z]{25}|imp-[0-9a-f]{64})$")
TARGET = re.compile(r"^[a-z][a-z0-9-]{0,31}$")
LEASE = re.compile(r"^[a-z0-9][a-z0-9.-]{0,62}$")
DIGEST = re.compile(r"^sha256:[0-9a-f]{64}$")
MAX_EXPIRY = timedelta(hours=6)
BUCKET = "openswarm-archive"


def utc(dt: datetime) -> str:
    return dt.astimezone(timezone.utc).replace(microsecond=0).isoformat().replace("+00:00", "Z")


def parse_time(text) -> datetime | None:
    if not isinstance(text, str):
        return None
    try:
        dt = datetime.fromisoformat(text.replace("Z", "+00:00"))
    except ValueError:
        return None
    return dt if dt.tzinfo is not None else None


def bad_address(value) -> bool:
    """`address` (ARCHIVE_CONTRACT.md §5.1) is optional; when present, `{host: non-empty string, port: 1..65535}`."""
    if value is None:
        return False
    if not isinstance(value, dict) or not isinstance(value.get("host"), str) or not value["host"]:
        return True
    port = value.get("port")
    return not (isinstance(port, int) and not isinstance(port, bool) and 1 <= port <= 65535)


def b64(data: bytes) -> str:
    return base64.urlsafe_b64encode(data).decode().rstrip("=")


def unb64(text: str) -> bytes:
    return base64.urlsafe_b64decode(text + "=" * (-len(text) % 4))


class State:
    def __init__(self, root: Path, token: str):
        self.root = root
        self.token = token
        self.secret = secrets.token_bytes(32)
        self.hosts: dict[str, dict] = {}
        self.runs: dict[str, dict] = {}
        self.requests: list[dict] = []
        self.api_up = True
        self.lock = threading.RLock()  # replies are logged under the same lock a route may hold
        (root / "store").mkdir(parents=True, exist_ok=True)

    # signing: blob URLs and host credentials
    def sign(self, *parts: str) -> str:
        return b64(hmac.new(self.secret, "\n".join(parts).encode(), hashlib.sha256).digest())

    # A blob URL is signed for one method, like a presigned S3 URL: the upload URL for PUT, the verify URL for
    # GET, which also admits HEAD. A URL signed for one method is refused for the other.
    def blob_url(self, base: str, method: str, key: str, exp: int) -> str:
        return f"{base}/blob/{key}?exp={exp}&sig={self.sign('blob', method, key, str(exp))}"

    def blob_ok(self, method: str, key: str, query: dict) -> bool:
        exp, sig = query.get("exp", [""])[0], query.get("sig", [""])[0]
        if not exp.isdigit() or int(exp) < time.time():
            return False
        signed_for = "GET" if method == "HEAD" else method
        return hmac.compare_digest(sig, self.sign("blob", signed_for, key, exp))

    def host_token(self, rid: str, target: str, lease: str, exp: int) -> str:
        payload = b64(json.dumps({"rid": rid, "target": target, "lease": lease, "exp": exp}).encode())
        return f"host.{payload}.{self.sign('host', payload)}"

    def read_host_token(self, token: str) -> dict | None:
        parts = token.split(".")
        if len(parts) != 3 or parts[0] != "host" or not hmac.compare_digest(parts[2], self.sign("host", parts[1])):
            return None
        claims = json.loads(unb64(parts[1]))
        return claims if claims.get("exp", 0) >= time.time() else {"expired": True}

    def object_path(self, key: str) -> Path:
        return self.root / "store" / key


def sha256_file(path: Path) -> str:
    h = hashlib.sha256()
    with open(path, "rb") as f:
        for chunk in iter(lambda: f.read(1 << 20), b""):
            h.update(chunk)
    return h.hexdigest()


class Handler(BaseHTTPRequestHandler):
    server_version = "openswarm-archive-stub/1"
    state: State
    base: str

    def log_message(self, *_):  # quiet
        pass

    # replies
    def send(self, status: int, body=None, headers=None, ctype="application/json"):
        data = b"" if body is None else (body if isinstance(body, bytes) else (json.dumps(body) + "\n").encode())
        self.send_response(status)
        if body is not None or self.command == "HEAD":
            self.send_header("Content-Type", ctype)
        headers = headers or {}
        for k, v in headers.items():
            self.send_header(k, v)
        # a HEAD reply states the object's size itself; one Content-Length per reply
        if not any(k.lower() == "content-length" for k in headers):
            self.send_header("Content-Length", str(len(data)))
        self.end_headers()
        if self.command != "HEAD":
            self.wfile.write(data)
        with self.state.lock:
            self.state.requests.append({"method": self.command, "path": self.path.split("?")[0], "status": status})

    def problem(self, status: int, title: str, detail: str = "", **extra):
        self.send(status, {"type": f"urn:openswarm:archive:{title}", "title": title, "status": status,
                           "detail": detail, **extra}, ctype="application/problem+json")

    def body_json(self):
        n = int(self.headers.get("Content-Length") or 0)
        raw = self.rfile.read(n) if n else b""
        try:
            v = json.loads(raw or b"{}")
        except ValueError:
            return None
        return v if isinstance(v, dict) else None

    # auth
    def controller(self) -> bool:
        return self.headers.get("Authorization") == f"Bearer {self.state.token}"

    def host_claims(self) -> dict | None:
        auth = self.headers.get("Authorization") or ""
        return self.state.read_host_token(auth[7:]) if auth.startswith("Bearer host.") else None

    # dispatch
    def route(self):
        url = urlsplit(self.path)
        path, query = url.path, parse_qs(url.query)
        if path.startswith("/admin/"):
            return self.admin(path)
        if path.startswith("/blob/"):
            return self.blob(path[len("/blob/"):], query)
        if not path.startswith("/v1/"):
            return self.problem(404, "not-found")
        if not self.state.api_up:
            return self.problem(503, "unavailable", "the stub's API is down for this test")
        parts = path[len("/v1/"):].strip("/").split("/")
        if self.command == "POST" and parts == ["hosts"]:
            return self.post_hosts()
        if self.command == "PATCH" and len(parts) == 3 and parts[0] == "hosts":
            return self.patch_host(parts[1], parts[2])
        if self.command == "POST" and parts == ["uploads"]:
            return self.post_uploads()
        if self.command == "POST" and parts == ["runs"]:
            return self.post_runs()
        if self.command == "GET" and parts == ["archive", "has"]:
            return self.gate(query)
        return self.problem(404, "not-found")

    def admin(self, path):
        if path == "/admin/api" and self.command == "POST":
            body = self.body_json() or {}
            self.state.api_up = bool(body.get("up", True))
            return self.send(200, {"up": self.state.api_up})
        if path == "/admin/requests":
            return self.send(200, {"requests": self.state.requests})
        if path == "/admin/state":
            return self.send(200, {"hosts": self.state.hosts, "runs": self.state.runs})
        return self.problem(404, "not-found")

    # 5.1
    def post_hosts(self):
        if not self.controller():
            return self.problem(401 if not self.host_claims() else 403, "unauthorized")
        body = self.body_json() or {}
        target, lease = body.get("target"), body.get("lease")
        if not (isinstance(target, str) and TARGET.match(target) and isinstance(lease, str) and LEASE.match(lease)):
            return self.problem(400, "bad-request", "target and lease are required and must be safe names")
        if bad_address(body.get("address")):
            return self.problem(400, "bad-request", "address must be {host, port} with a port in 1..65535")
        key = f"{target}/{lease}"
        with self.state.lock:
            new = key not in self.state.hosts
            row = self.state.hosts.setdefault(key, {"target": target, "lease": lease, "state": "up"})
            for k in ("region", "size", "kit", "controller", "started_at", "address"):
                if body.get(k) is not None:
                    row[k] = body[k]
            reply = {"host_key": key, **({"address": row["address"]} if row.get("address") else {})}
        return self.send(201 if new else 200, reply)

    def patch_host(self, target, lease):
        if not self.controller():
            return self.problem(401 if not self.host_claims() else 403, "unauthorized")
        body = self.body_json() or {}
        key = f"{target}/{lease}"
        with self.state.lock:
            row = self.state.hosts.get(key)
            if row is None:
                return self.problem(404, "not-found", f"no host {key}")
            gone, readdress = body.get("state") == "gone", "address" in body
            if body.get("state") not in (None, "gone") or not (gone or readdress):
                return self.problem(400, "bad-request", "the body is state: gone, a new address, or both")
            if readdress and (body["address"] is None or bad_address(body["address"])):
                return self.problem(400, "bad-request", "address must be {host, port} with a port in 1..65535")
            if readdress:
                row["address"] = body["address"]
            if gone:
                row["state"] = "gone"
                row["gone_at"] = utc(datetime.now(timezone.utc))
            reply = {"host_key": key, "state": row["state"], **({"address": row["address"]} if row.get("address") else {})}
        return self.send(200, reply)

    # 5.2
    def post_uploads(self):
        if not self.controller():
            return self.problem(401 if not self.host_claims() else 403, "unauthorized")
        body = self.body_json() or {}
        target, lease, rid = body.get("target"), body.get("lease"), body.get("rid")
        if not (isinstance(target, str) and TARGET.match(target) and isinstance(lease, str) and LEASE.match(lease)):
            return self.problem(400, "bad-request", "target and lease must be safe names")
        if not (isinstance(rid, str) and RID.match(rid)):
            return self.problem(400, "bad-request", "rid must be a ULID or imp-<hex>")
        asked = parse_time(body.get("expires_at"))
        now = datetime.now(timezone.utc)
        if asked is None or asked <= now:
            return self.problem(400, "bad-request", "expires_at must be an RFC 3339 time in the future")
        expires = min(asked, now + MAX_EXPIRY)
        exp = int(expires.timestamp())
        key = f"inbox/{target}/{lease}/{rid}.tar.zst"
        with self.state.lock:
            self.state.hosts.setdefault(f"{target}/{lease}", {"target": target, "lease": lease, "state": "up",
                                                            "controller": "implicit"})
        grant = {
            "url": self.state.blob_url(self.base, "PUT", key, exp),
            "method": "PUT",
            "headers": {"content-type": "application/zstd"},
            "expires_at": utc(expires),
            "store": {"kind": "local", "bucket": BUCKET, "key_prefix": f"inbox/{target}/{lease}/", "key": key},
            "verify": {"url": self.state.blob_url(self.base, "GET", key, exp), "method": "HEAD", "headers": {}},
            "notice": {"url": f"{self.base}/v1/runs", "method": "POST",
                       "headers": {"authorization": f"Bearer {self.state.host_token(rid, target, lease, exp)}"}},
        }
        return self.send(201, grant)

    # 5.3
    def post_runs(self):
        body = self.body_json() or {}
        rid, target, lease, state = body.get("rid"), body.get("target"), body.get("lease"), body.get("state")
        claims = None if self.controller() else self.host_claims()
        if not self.controller():
            if claims is None:
                return self.problem(401, "unauthorized")
            if claims.get("expired"):
                return self.problem(401, "unauthorized", "the grant expired")
            scoped = state == "sealed" and (claims["rid"], claims["target"], claims["lease"]) == (rid, target, lease)
            if not scoped:
                return self.problem(403, "forbidden", "the host credential covers one sealed notice")
        if not (isinstance(rid, str) and RID.match(rid) and isinstance(target, str) and isinstance(lease, str)):
            return self.problem(400, "bad-request", "rid, target and lease are required")
        if state not in ("planned", "sealed"):
            return self.problem(400, "bad-request", "state must be planned or sealed")
        secs = body.get("duration_secs")
        if state == "planned" and secs is not None and not (isinstance(secs, int) and not isinstance(secs, bool)
                                                             and secs >= 0):
            return self.problem(400, "bad-request", "duration_secs must be a non-negative integer")
        with self.state.lock:
            run = self.state.runs.setdefault(rid, {"rid": rid, "target": target, "lease": lease, "state": "planned",
                                                   "archive": True})
            if state == "planned":
                run["archive"] = body.get("archive", True) is not False
                for k in ("source_name", "world", "agents", "spec_digest", "duration_secs"):
                    if body.get(k) is not None:
                        run[k] = body[k]
                reply = {"rid": rid, "state": run["state"], "archive": run["archive"]}
                if run.get("duration_secs") is not None:
                    reply["duration_secs"] = run["duration_secs"]
                return self.send(202, reply)
            digest, size, key = body.get("digest"), body.get("size"), body.get("object_key")
            if not (isinstance(digest, str) and DIGEST.match(digest)):
                return self.problem(400, "bad-request", "digest must be sha256:<64 hex>")
            if key != f"inbox/{target}/{lease}/{rid}.tar.zst":
                return self.problem(400, "bad-request", "object_key must be inbox/<target>/<lease>/<rid>.tar.zst")
            if run["state"] in ("sealed", "secured", "mismatch") and run.get("digest") == digest:
                return self.problem(409, "conflict", "this rid and digest are already held", digest=digest)
            if run["state"] == "secured":
                return self.problem(409, "conflict", "this rid is secured under another digest",
                                    digest=run["digest"])
            run.update(digest=digest, size=size, object_key=key, sealed_at=body.get("sealed_at"), state="sealed")
            if body.get("source_name"):
                run["source_name"] = body["source_name"]
            # a partial bundle's label (§5.3, additive) and a backfill's `backfill: {source, host}`
            # (RM-0006 AR-11, additive): kept as sent, so a test sees them arrive
            for k in ("partial", "failure_kind", "backfill"):
                if k in body:
                    run[k] = body[k]
            # verification, at once: the object's bytes against the notice
            obj = self.state.object_path(key)
            if obj.is_file() and f"sha256:{sha256_file(obj)}" == digest and obj.stat().st_size == size:
                raw = self.state.object_path(f"raw/{rid}.tar.zst")
                raw.parent.mkdir(parents=True, exist_ok=True)
                raw.write_bytes(obj.read_bytes())
                run["state"] = "secured"
            else:
                run["state"] = "mismatch" if obj.is_file() else "missing"
            return self.send(202, {"rid": rid, "state": "sealed"})

    # 5.4
    def gate(self, query):
        if not self.controller():
            return self.problem(401 if not self.host_claims() else 403, "unauthorized")
        target, lease = query.get("target", [""])[0], query.get("lease", [""])[0]
        secured, missing, states = [], [], {}
        with self.state.lock:
            for rid, run in sorted(self.state.runs.items()):
                if (run["target"], run["lease"]) != (target, lease) or run.get("archive") is False:
                    continue
                stored = run["state"] == "secured" and self.state.object_path(f"raw/{rid}.tar.zst").is_file()
                (secured if stored else missing).append(rid)
                states[rid] = "secured" if stored else run["state"]
        return self.send(200, {"secured": secured, "missing": missing, "ok": not missing, "states": states})

    # the blob store
    def blob(self, key, query):
        if self.command not in ("PUT", "HEAD", "GET"):
            return self.problem(405, "method-not-allowed")
        if "/../" in f"/{key}/" or key.startswith("/") or not self.state.blob_ok(self.command, key, query):
            return self.problem(401, "unauthorized", "the signed URL is invalid or expired")
        path = self.state.object_path(key)
        if self.command == "PUT":
            n = int(self.headers.get("Content-Length") or 0)
            path.parent.mkdir(parents=True, exist_ok=True)
            h = hashlib.sha256()
            with open(path, "wb") as f:
                left = n
                while left > 0:
                    chunk = self.rfile.read(min(1 << 20, left))
                    if not chunk:
                        break
                    f.write(chunk)
                    h.update(chunk)
                    left -= len(chunk)
            return self.send(201, b"", headers={"ETag": f'"{h.hexdigest()}"'}, ctype="text/plain")
        if not path.is_file():
            return self.problem(404, "not-found")
        etag = f'"{sha256_file(path)}"'
        if self.command == "HEAD":
            return self.send(200, b"", headers={"ETag": etag, "Content-Length": str(path.stat().st_size)},
                             ctype="application/zstd")
        return self.send(200, path.read_bytes(), headers={"ETag": etag}, ctype="application/zstd")

    do_GET = do_POST = do_PUT = do_HEAD = do_PATCH = do_DELETE = route


def main(argv: list[str]) -> int:
    ap = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    ap.add_argument("--state", required=True, help="the stub's directory: its blob store")
    ap.add_argument("--token", required=True, help="the controller's bearer token")
    ap.add_argument("--port", type=int, default=0, help="loopback port (0 picks one)")
    args = ap.parse_args(argv)
    server = ThreadingHTTPServer(("127.0.0.1", args.port), Handler)
    server.daemon_threads = True
    port = server.server_address[1]
    Handler.state = State(Path(args.state), args.token)
    Handler.base = f"http://127.0.0.1:{port}"
    print(json.dumps({"url": f"{Handler.base}/v1", "port": port}), flush=True)
    try:
        server.serve_forever(poll_interval=0.2)
    except KeyboardInterrupt:
        pass
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
