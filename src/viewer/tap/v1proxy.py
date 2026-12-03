"""v1proxy: forward GET /v1/* from the viewer's tap to an `openswarm.events/1` provider, unbuffered.

The provider binds loopback and sends no CORS (LIVE_API.md §7), so the page talks to its own origin and the tap
forwards: the path and query verbatim, the `Accept` and `Last-Event-ID` headers, the upstream status and
Content-Type back. Bodies stream through as they arrive, so SSE flows line by line and an NDJSON page is not held.
Only GET (and HEAD) pass; anything else is 405. Python 3.9, stdlib only.

    forward(handler, upstream)   handler: a BaseHTTPRequestHandler mid-request; upstream: "http://127.0.0.1:8796"
    forward(handler, upstream, path="/v1/archive/runs", headers={"Authorization": "..."})
                                 the same, to another path on the upstream, with headers added (tap/archiveproxy.py);
                                 an https upstream is reached over TLS with the system's trust store
"""
import http.client
import json
import socket
from urllib.parse import urlsplit

FORWARD = ("Accept", "Last-Event-ID", "If-None-Match", "Range")
PASS_BACK = ("Content-Type", "Cache-Control", "ETag", "Content-Range", "Accept-Ranges", "Content-Disposition", "Retry-After", "X-Schema", "X-Head")
CHUNK = 65536


def _problem(h, code, title, detail=None):
    body = json.dumps({"type": "about:blank", "title": title, "status": code, "detail": detail}).encode()
    h.send_response(code)
    h.send_header("Content-Type", "application/problem+json")
    h.send_header("Content-Length", str(len(body)))
    h.end_headers()
    if h.command != "HEAD":
        h.wfile.write(body)


def forward(h, upstream, timeout=10.0, path=None, headers=None, stream_timeout=None):
    """Proxy the handler's current request to `upstream` + `path` (default: the same path). Returns when the body has
    been relayed. `headers` are added to the forwarded request and override the client's; they are never echoed back.
    `stream_timeout` bounds each read of the body once the headers are in: None (the default) never times out, which
    an SSE stream with its 15 s keepalives needs; a finite page should pass a number."""
    if h.command not in ("GET", "HEAD"):
        return _problem(h, 405, "method not allowed", "the live API is read-only: GET only")
    u = urlsplit(upstream)
    if u.scheme not in ("http", "https", "") or not u.hostname:
        return _problem(h, 502, "bad upstream", upstream)
    hdrs = {"Host": u.netloc, "Connection": "close", "Accept-Encoding": "identity"}
    for k in FORWARD:
        v = h.headers.get(k)
        if v:
            hdrs[k] = v
    hdrs.update(headers or {})
    target = u.path.rstrip("/") + (path if path is not None else h.path)   # an upstream with a base path keeps it
    if u.scheme == "https":
        conn = http.client.HTTPSConnection(u.hostname, u.port or 443, timeout=timeout)
    else:
        conn = http.client.HTTPConnection(u.hostname, u.port or 80, timeout=timeout)
    try:
        conn.request(h.command, target, headers=hdrs)
        resp = conn.getresponse()
    except (OSError, http.client.HTTPException) as e:
        conn.close()
        return _problem(h, 502, "upstream unreachable", f"{upstream}: {e}")
    try:
        h.send_response(resp.status)
        length = resp.getheader("Content-Length")
        for k in PASS_BACK:
            v = resp.getheader(k)
            if v:
                h.send_header(k, v)
        h.send_header("X-Content-Type-Options", "nosniff")
        if length is not None:
            h.send_header("Content-Length", length)
        else:
            h.close_connection = True   # a stream ends when the upstream closes; so does this connection
        h.end_headers()
        if h.command == "HEAD":
            return
        if conn.sock is not None:
            conn.sock.settimeout(stream_timeout)   # None for SSE: a keepalive comes every 15 s; finite for a page
        while True:
            chunk = resp.read1(CHUNK) if hasattr(resp, "read1") else resp.read(CHUNK)
            if not chunk:
                break
            h.wfile.write(chunk)
            h.wfile.flush()
    except (BrokenPipeError, ConnectionResetError, socket.timeout, OSError):
        pass
    finally:
        try:
            conn.close()
        except OSError:
            pass
