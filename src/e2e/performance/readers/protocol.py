"""Bounded parser for the current provider's HTTP/1 SSE response, not a general client."""

from __future__ import annotations

import asyncio
import json
import re


class Refused(ValueError):
    """A stable local error code; never include response content or exception text."""


def integer(value):
    if type(value) is not int or not 0 <= value < 2**64:
        raise Refused("BAD_CURSOR")
    return value


def object_json(raw):
    def pairs(items):
        result = {}
        for key, value in items:
            if key in result:
                raise Refused("DUPLICATE_JSON_KEY")
            result[key] = value
        return result

    def constant(_):
        raise Refused("BAD_JSON")

    try:
        value = json.loads(raw, object_pairs_hook=pairs, parse_constant=constant)
    except (ValueError, RecursionError, UnicodeError) as error:
        raise Refused("BAD_JSON") from error
    if not isinstance(value, dict):
        raise Refused("BAD_JSON")
    return value


async def headers(reader, maximum):
    """No redirects, compression, trailers, ambiguous framing or oversized headers."""
    try:
        raw = await reader.readuntil(b"\r\n\r\n")
    except (asyncio.LimitOverrunError, asyncio.IncompleteReadError) as error:
        raise Refused("BAD_HTTP_HEADERS") from error
    if len(raw) > maximum:
        raise Refused("HEADER_BYTES_LIMIT")
    lines = raw[:-4].split(b"\r\n")
    if not re.fullmatch(rb"HTTP/1\.[01] 200(?: [\x20-\x7e]*)?", lines[0]):
        raise Refused("HTTP_STATUS")
    values = {}
    for line in lines[1:]:
        key, separator, value = line.partition(b":")
        key = key.lower()
        if not separator or not re.fullmatch(rb"[a-z0-9-]+", key) or key in values:
            raise Refused("BAD_HTTP_HEADERS")
        values[key] = value.strip().lower()
    if values.get(b"content-type", b"").split(b";")[0] != b"text/event-stream":
        raise Refused("CONTENT_TYPE")
    if values.get(b"content-encoding", b"identity") != b"identity":
        raise Refused("CONTENT_ENCODING")
    encoding, length = values.get(b"transfer-encoding"), values.get(b"content-length")
    if encoding is not None:
        if encoding != b"chunked" or length is not None:
            raise Refused("HTTP_FRAMING")
        framing = ("chunked", None)
    elif length is not None:
        if not re.fullmatch(rb"[0-9]{1,20}", length):
            raise Refused("HTTP_FRAMING")
        framing = ("length", int(length))
    else:
        framing = ("eof", None)
    return len(raw), framing


async def chunks(reader, framing, size):
    """Yield bounded decoded body chunks. Outer deadlines cover every await."""
    mode, remaining = framing
    while True:
        if mode == "chunked":
            try:
                line = await reader.readuntil(b"\r\n")
            except (asyncio.IncompleteReadError, asyncio.LimitOverrunError) as error:
                raise Refused("TRUNCATED_HTTP_BODY") from error
            if not re.fullmatch(rb"[0-9a-fA-F]{1,16}\r\n", line):
                raise Refused("HTTP_CHUNK")
            remaining = int(line[:-2], 16)
            if remaining == 0:
                if await reader.readexactly(2) != b"\r\n":
                    raise Refused("HTTP_TRAILERS_UNSUPPORTED")
                return
        elif mode == "length" and remaining == 0:
            return
        while remaining is None or remaining > 0:
            data = await reader.read(size if remaining is None else min(size, remaining))
            if not data:
                if mode == "eof":
                    return
                raise Refused("TRUNCATED_HTTP_BODY")
            if remaining is not None:
                remaining -= len(data)
            yield data
            if mode != "chunked":
                break
        if mode == "chunked" and await reader.readexactly(2) != b"\r\n":
            raise Refused("HTTP_CHUNK")


class Stream:
    """One SSE connection, sharing its reader's cursor across reconnections."""

    def __init__(self, state, rid, maximum):
        self.state, self.rid, self.maximum = state, rid, maximum
        self.buffer = bytearray()
        self.lines = []
        self.frame_bytes = 0
        self.hello = False
        self.pending_gap = None

    def feed(self, data):
        self.buffer.extend(data)
        while b"\n" in self.buffer:
            line, _, rest = self.buffer.partition(b"\n")
            self.buffer = bytearray(rest)
            self.frame_bytes += len(line) + 1
            if self.frame_bytes > self.maximum:
                raise Refused("SSE_FRAME_LIMIT")
            line = bytes(line).removesuffix(b"\r")
            if line:
                self.lines.append(line)
            else:
                self.frame()
                self.lines = []
                self.frame_bytes = 0
        if self.frame_bytes + len(self.buffer) > self.maximum:
            raise Refused("SSE_FRAME_LIMIT")

    def frame(self):
        fields, data, comments = {}, [], 0
        for line in self.lines:
            if line.startswith(b":"):
                comments += 1
                continue
            key, separator, value = line.partition(b":")
            if not separator or key not in (b"id", b"event", b"data"):
                raise Refused("SSE_FIELD")
            value = value.removeprefix(b" ")
            if key == b"data":
                data.append(value)
            elif key in fields:
                raise Refused("SSE_DUPLICATE_FIELD")
            else:
                fields[key] = value
        self.state["comments"] += comments
        if not fields and not data:
            return
        if b"event" not in fields or not data:
            raise Refused("SSE_FRAME")
        event = fields[b"event"]
        value = object_json(b"\n".join(data))
        ident = fields.get(b"id")
        if ident is not None:
            if not re.fullmatch(rb"[0-9]{1,20}", ident):
                raise Refused("BAD_CURSOR")
            ident = integer(int(ident))
        if not self.hello:
            head = integer(value.get("head"))
            retained = value.get("retained")
            if not isinstance(retained, dict):
                raise Refused("BAD_HELLO")
            integer(retained.get("from"))
            integer(retained.get("to"))
            if (event != b"hello" or ident is not None or value.get("schema") != "openswarm.events/1"
                    or value.get("rid") != self.rid or head < self.state["cursor"]
                    or value.get("retained") != {"from": int(head > 0), "to": head}):
                raise Refused("BAD_HELLO")
            self.hello = True
            self.state["hellos"] += 1
            self.state["head_last_hello"] = head
            return
        if self.pending_gap is not None and event != b"snapshot":
            raise Refused("MISSING_SNAPSHOT")
        if event == b"gap":
            start, end = integer(value.get("fromSeq")), integer(value.get("toSeq"))
            if ident is not None or start != self.state["cursor"] + 1 or end < start:
                raise Refused("BAD_GAP")
            self.pending_gap = (start, end)
            self.state["gaps"] += 1
        elif event == b"snapshot":
            if (self.pending_gap is None or ident != self.pending_gap[1]
                    or integer(value.get("head")) != ident or value.get("rid") != self.rid
                    or value.get("schema") != "openswarm.events/1"):
                raise Refused("BAD_SNAPSHOT")
            self.state["skipped_events"] += ident - self.state["cursor"]
            self.state["cursor"] = ident
            self.state["snapshots"] += 1
            self.pending_gap = None
        else:
            kind = value.get("kind")
            if (ident != self.state["cursor"] + 1 or integer(value.get("seq")) != ident
                    or value.get("rid") != self.rid or not isinstance(kind, str)
                    or not re.fullmatch(r"[a-zA-Z0-9._-]{1,128}", kind) or kind.encode() != event):
                raise Refused("EVENT_SEQUENCE")
            self.state["cursor"] = ident
            self.state["events"] += 1

    def partial(self):
        return bool(self.buffer or self.lines or self.pending_gap)
