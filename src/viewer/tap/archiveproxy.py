"""archiveproxy: the tap's door to the archiver (ADR-0006 §05, the archiver's read routes; RM-0006 VW-2).

The page asks its own origin for `/archive/v1/...`; the tap forwards to `<archive url>/v1/...` with the reader
credential added here, server-side. The browser never holds the password: it comes from the environment
(`OPENSWARM_ARCHIVE_READER_PASSWORD`) or a 0600 file (`serve --archive-password-file`), is never logged, never
echoed in `/api/source`, and is sent only to archive URLs the operator named with `--archive-url` (repeatable).
`POST /api/source` switches the source (`local` or `archive`) and, among the named URLs, which archive; a URL that
was not named is refused, so a page on this machine cannot redirect the credential. Python 3.9, stdlib only.

    src = Source(["https://archive.example"], load_password(path_or_None))
    src.forward(handler)        GET /archive/v1/archive/runs?after= -> GET https://archive.example/v1/archive/runs?after=
    src.describe()              {"source", "url", "urls", "hasPassword", "prefix"}: what the page may know
    src.switch({"source": "archive", "url": "..."}) -> (body, status)
"""
import os
import re
import stat
import sys
import threading
from urllib.parse import urlsplit

import v1proxy

ENV = "OPENSWARM_ARCHIVE_READER_PASSWORD"
PREFIX = "/archive"
ARCHIVE_ROOT = "/v1/archive"          # the only upstream path family the credential may travel to
BAD_ESCAPE = re.compile(r"%(2[ef]|5c)", re.IGNORECASE)   # an encoded slash, dot or backslash
STREAM_TIMEOUT = 30.0                 # an archive page is finite: a body that stalls this long is dropped
SOURCES = ("local", "archive")


def auth_header(password):
    """The one place the credential scheme lives. The archiver takes a bearer token (ADR-0006 §09 Auth); for HTTP
    Basic return {"Authorization": "Basic " + base64(b"reader:" + password)} instead."""
    return {"Authorization": "Bearer " + password}


def load_password(path=None):
    """The reader password: the 0600 file at `path` when given (first line, stripped), else the environment.
    Returns None when neither has one. Exits with a message when the file is readable by others."""
    if path:
        try:
            st = os.stat(path)
        except OSError as e:
            sys.exit(f"osviz: --archive-password-file: {e}")
        if not stat.S_ISREG(st.st_mode):
            sys.exit(f"osviz: --archive-password-file: {path} is not a regular file")
        if st.st_mode & 0o077:
            sys.exit(f"osviz: --archive-password-file: {path} must be mode 0600 (it is {stat.S_IMODE(st.st_mode):04o})")
        with open(path, encoding="utf-8") as f:
            pw = f.readline().strip()
        return pw or None
    return os.environ.get(ENV) or None


def normalize(url):
    """An archive URL as given on the command line: scheme and host required, no trailing slash; a trailing `/v1`
    (the spelling in openswarm.toml's [archive] url) is dropped since every forwarded path starts with /v1."""
    u = urlsplit(url)
    if u.scheme not in ("http", "https") or not u.hostname:
        raise ValueError(f"not an http(s) URL: {url}")
    if u.username is not None or u.password is not None or "@" in u.netloc:
        raise ValueError(f"userinfo is not allowed in an archive URL (the credential comes from {ENV} or --archive-password-file): {url}")
    path = u.path.rstrip("/")
    if path.endswith("/v1"):
        path = path[:-3]
    return f"{u.scheme}://{u.netloc}{path}"


class Source:
    """Which source the page replays from and where the archive is. Debug and str never show the password."""

    def __init__(self, urls, password, source="local"):
        self.urls = []
        for u in urls or []:
            n = normalize(u)
            if n not in self.urls:
                self.urls.append(n)
        self.url = self.urls[0] if self.urls else None
        self.source = source if source in SOURCES else "local"
        self._password = password
        self.lock = threading.Lock()

    def __repr__(self):
        return f"Source(source={self.source!r}, url={self.url!r}, urls={len(self.urls)}, password={'set' if self._password else 'none'})"

    __str__ = __repr__

    def describe(self):
        with self.lock:
            return {"source": self.source, "url": self.url, "urls": list(self.urls), "hasPassword": bool(self._password), "prefix": PREFIX}

    def switch(self, body):
        """Apply a POST /api/source body. Returns (json body, status)."""
        if not isinstance(body, dict):
            return {"error": "bad json"}, 400
        source = body.get("source")
        url = body.get("url")
        if source is not None and source not in SOURCES:
            return {"error": f"source must be one of {', '.join(SOURCES)}"}, 400
        if url is not None:
            try:
                url = normalize(str(url))
            except ValueError as e:
                return {"error": str(e)}, 400
            if url not in self.urls:
                return {"error": "unknown archive url: name it when starting the tap (serve --archive-url URL)"}, 403
        if source == "archive" and not (url or self.url):
            return {"error": "no archive configured: start the tap with --archive-url URL"}, 503
        with self.lock:
            if url is not None:
                self.url = url
            if source is not None:
                self.source = source
        return self.describe(), 200

    def forward(self, h):
        """Relay GET /archive/v1/archive[/...] to the current archive URL with the credential added. Only the archiver's
        read routes pass: the path (query split off) must be /v1/archive or start with /v1/archive/, with no empty, `.`
        or `..` segment, no encoded slash, dot or backslash (%2f, %2e, %5c, any case) and no backslash, so the credential never travels
        to another route or host path."""
        sp = urlsplit(h.path)
        path = sp.path[len(PREFIX):]
        ok = (path == ARCHIVE_ROOT or path.startswith(ARCHIVE_ROOT + "/")) and "\\" not in path and not BAD_ESCAPE.search(path)
        ok = ok and all(seg not in ("", ".", "..") for seg in path[1:].split("/"))
        if not ok:
            return v1proxy._problem(h, 404, "not found", f"archive routes live under {PREFIX}{ARCHIVE_ROOT}/")
        with self.lock:
            url, pw = self.url, self._password
        if not url:
            return v1proxy._problem(h, 503, "no archive configured", "start the tap with --archive-url URL")
        target = path + ("?" + sp.query if sp.query else "")
        return v1proxy.forward(h, url, path=target, headers=auth_header(pw) if pw else None, stream_timeout=STREAM_TIMEOUT)
