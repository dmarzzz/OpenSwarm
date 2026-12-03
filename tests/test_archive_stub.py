"""The archive test double's blob routes (tests/archive_stub.py) behave like presigned object-store URLs: each grant
URL is bound to its method, and a HEAD reply carries exactly one Content-Length."""

from __future__ import annotations

import http.client
import json
import subprocess
import sys
import urllib.request
from collections.abc import Iterator
from datetime import datetime, timedelta, timezone
from pathlib import Path
from urllib.parse import urlsplit

import pytest

STUB = Path(__file__).with_name("archive_stub.py")
TOKEN = "stub-unit-token"
RID = "01M52HXAJ0BRMJXDQH542GA5Y2"
BUNDLE = b"bundle bytes for the stub test"


@pytest.fixture
def stub(tmp_path: Path) -> Iterator[str]:
    proc = subprocess.Popen([sys.executable, "-I", str(STUB), "--state", str(tmp_path / "stub"), "--token", TOKEN,
                             "--port", "0"], stdout=subprocess.PIPE, stderr=subprocess.DEVNULL, text=True)
    try:
        assert proc.stdout is not None
        yield json.loads(proc.stdout.readline())["url"]
    finally:
        proc.kill()
        proc.wait()


def grant(url: str) -> dict:
    expires = (datetime.now(timezone.utc) + timedelta(hours=1)).isoformat().replace("+00:00", "Z")
    body = json.dumps({"target": "dev", "lease": "unit-host", "rid": RID, "expires_at": expires}).encode()
    req = urllib.request.Request(f"{url}/uploads", data=body, method="POST",
                                 headers={"authorization": f"Bearer {TOKEN}", "content-type": "application/json"})
    with urllib.request.urlopen(req, timeout=10) as r:
        assert r.status == 201
        return json.loads(r.read())


def request(method: str, url: str, body: bytes | None = None) -> http.client.HTTPResponse:
    parts = urlsplit(url)
    conn = http.client.HTTPConnection(parts.hostname, parts.port, timeout=10)
    conn.request(method, f"{parts.path}?{parts.query}", body=body)
    resp = conn.getresponse()
    resp.read()
    conn.close()
    return resp


def test_upload_and_verify_urls_are_bound_to_their_methods(stub: str) -> None:
    g = grant(stub)
    assert g["method"] == "PUT" and g["verify"]["method"] == "HEAD"
    assert g["url"] != g["verify"]["url"]
    assert request("PUT", g["url"], BUNDLE).status == 201
    # the read-only verify URL never overwrites the bundle, and the upload URL never reads it
    assert request("PUT", g["verify"]["url"], b"overwritten").status == 401
    assert request("GET", g["url"]).status == 401
    assert request("HEAD", g["url"]).status == 401
    assert request("DELETE", g["verify"]["url"]).status == 405
    assert request("POST", g["url"], b"x").status == 405
    with urllib.request.urlopen(g["verify"]["url"], timeout=10) as r:
        assert r.read() == BUNDLE


def test_head_states_the_object_size_once(stub: str) -> None:
    g = grant(stub)
    assert request("PUT", g["url"], BUNDLE).status == 201
    head = request("HEAD", g["verify"]["url"])
    assert head.status == 200
    assert head.headers.get_all("Content-Length") == [str(len(BUNDLE))]
    assert head.headers["ETag"]
