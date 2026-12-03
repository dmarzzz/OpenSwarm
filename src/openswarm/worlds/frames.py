"""Frames: what a task shows the page of its state, with no page code of its own (contract shape TaskFrame).

A frame is the data of one `task.frame` event: a grid (a board, a map, a picture), an image already in the lab's
object store, a small table or a text. The engine (engine.emit_frame) takes a frame from any task, built-in or a
bundle, checks it here, and throttles frames by game time so a replay emits the same ones:

- a frame is at most MAX_FRAME_BYTES of compact JSON; a grid at most MAX_CELLS cells and MAX_PALETTE colours;
- at most one frame every SLOT_MS of game time per attempt (4 a second); a frame that arrives before its slot waits,
  and a newer frame of the same id replaces a waiting one, so the page always ends on the newest state of each id;
- at most MAX_IDS ids and MAX_FRAMES frames per attempt; what is over is dropped and said once (task.frame.dropped);
- at the close every waiting frame is emitted, whatever the slot.

check(frame) -> (clean frame, None) or (None, why). Nothing here trusts the frame: a bundle's code made it.
"""
import base64
import json
import re

MAX_FRAME_BYTES = 32 * 1024
MAX_CELLS = 256 * 256
MAX_SIDE = 256
MAX_PALETTE = 64
MAX_IDS = 64
MAX_FRAMES = 4000
SLOT_MS = 250
MAX_TEXT = 2000
MAX_TABLE_ROWS, MAX_TABLE_COLS, MAX_CELL_TEXT = 50, 16, 200
COLOUR = re.compile(r'^#[0-9a-fA-F]{6}$')
FRAME_ID = re.compile(r'^[A-Za-z0-9][A-Za-z0-9._-]{0,63}$')
SHA256 = re.compile(r'^[0-9a-f]{64}$')
IMAGE_TYPES = ('image/png', 'image/jpeg', 'image/webp', 'image/gif', 'image/svg+xml')
KIND = 'task.frame'


def _title(value):
    if value is None:
        return None
    if not isinstance(value, str):
        raise ValueError('title must be text or null')
    return value[:120]


def _int(value, what, lo, hi):
    if isinstance(value, bool) or not isinstance(value, int) or not lo <= value <= hi:
        raise ValueError('%s must be a whole number from %d to %d' % (what, lo, hi))
    return value


def cells_of(frame):
    """The palette index of every cell of a checked grid, row by row (from rle or b64)."""
    if frame.get('rle') is not None:
        out = []
        r = frame['rle']
        for i in range(0, len(r), 2):
            out += [r[i + 1]] * r[i]
        return out
    return list(base64.b64decode(frame['b64']))


def _grid(f):
    w, h = _int(f.get('w'), 'w', 1, MAX_SIDE), _int(f.get('h'), 'h', 1, MAX_SIDE)
    if w * h > MAX_CELLS:
        raise ValueError('a grid holds at most %d cells' % MAX_CELLS)
    pal = f.get('palette')
    if not isinstance(pal, list) or not 1 <= len(pal) <= MAX_PALETTE or not all(isinstance(c, str) and COLOUR.match(c) for c in pal):
        raise ValueError('palette must be 1 to %d colours written #rrggbb' % MAX_PALETTE)
    out = {'variant': 'grid', 'id': f['id'], 'title': _title(f.get('title')), 'w': w, 'h': h, 'palette': [c.lower() for c in pal]}
    if f.get('rle') is not None:
        r = f['rle']
        if not isinstance(r, list) or len(r) % 2 or len(r) > 2 * w * h:
            raise ValueError('rle must be [count, index, ...] pairs')
        total = 0
        for i in range(0, len(r), 2):
            n, c = r[i], r[i + 1]
            if isinstance(n, bool) or isinstance(c, bool) or not isinstance(n, int) or not isinstance(c, int) or n < 1 or not 0 <= c < len(pal):
                raise ValueError('rle pair %d: a count of at least 1 and a palette index below %d' % (i // 2, len(pal)))
            total += n
        if total != w * h:
            raise ValueError('rle covers %d cells, the grid has %d' % (total, w * h))
        out['rle'] = list(r)
    elif isinstance(f.get('b64'), str):
        try:
            raw = base64.b64decode(f['b64'], validate=True)
        except (ValueError, TypeError):
            raise ValueError('b64 is not base64')
        if len(raw) != w * h or any(b >= len(pal) for b in raw):
            raise ValueError('b64 must hold w*h bytes, each a palette index')
        out['b64'] = f['b64']
    else:
        raise ValueError('a grid needs rle (a list) or b64 (text)')
    return out


def _table(f):
    cols = f.get('columns')
    if not isinstance(cols, list) or not 1 <= len(cols) <= MAX_TABLE_COLS or not all(isinstance(c, str) for c in cols):
        raise ValueError('columns must be 1 to %d names' % MAX_TABLE_COLS)
    rows = f.get('rows')
    if not isinstance(rows, list) or len(rows) > MAX_TABLE_ROWS:
        raise ValueError('rows must be a list of at most %d rows' % MAX_TABLE_ROWS)
    clean = []
    for row in rows:
        if not isinstance(row, list) or len(row) > MAX_TABLE_COLS:
            raise ValueError('a row is a list of at most %d cells' % MAX_TABLE_COLS)
        cells = []
        for c in row:
            if c is None or (isinstance(c, (int, float)) and not isinstance(c, bool) and c == c and abs(c) != float('inf')):
                cells.append(c)
            elif isinstance(c, str):
                cells.append(c[:MAX_CELL_TEXT])
            else:
                raise ValueError('a table cell is text, a number or null')
        clean.append(cells)
    return {'variant': 'table', 'id': f['id'], 'title': _title(f.get('title')), 'columns': [c[:MAX_CELL_TEXT] for c in cols], 'rows': clean}


def _text(f):
    if not isinstance(f.get('text'), str):
        raise ValueError('a text frame needs text')
    return {'variant': 'text', 'id': f['id'], 'title': _title(f.get('title')), 'text': f['text'][:MAX_TEXT]}


def _image(f):
    if not isinstance(f.get('sha256'), str) or not SHA256.match(f['sha256']):
        raise ValueError('an image frame names its object by sha256 (64 hex)')
    if f.get('type') not in IMAGE_TYPES:
        raise ValueError('type must be one of %s' % ', '.join(IMAGE_TYPES))
    out = {'variant': 'image', 'id': f['id'], 'title': _title(f.get('title')), 'sha256': f['sha256'], 'type': f['type']}
    for k in ('w', 'h'):
        out[k] = None if f.get(k) is None else _int(f.get(k), k, 1, 8192)
    return out


CHECKS = {'grid': _grid, 'table': _table, 'text': _text, 'image': _image}


def check(frame):
    """(clean frame, None) or (None, why it was refused)."""
    try:
        if not isinstance(frame, dict):
            raise ValueError('a frame is an object')
        if frame.get('variant') not in CHECKS:
            raise ValueError('variant must be one of %s' % ', '.join(sorted(CHECKS)))
        if not isinstance(frame.get('id'), str) or not FRAME_ID.match(frame['id']):
            raise ValueError('id must be 1 to 64 of A-Z a-z 0-9 . _ - (starting with a letter or digit)')
        clean = CHECKS[frame['variant']](frame)
    except ValueError as exc:
        return None, str(exc)
    if len(json.dumps(clean, separators=(',', ':'))) > MAX_FRAME_BYTES:
        return None, 'a frame is at most %d bytes of JSON' % MAX_FRAME_BYTES
    return clean, None


class Throttle:
    """The frame slots of one engine, by game time only (so a replay makes the same choices).

        offer(now_ms, actor, frame) -> 'now' (emit it), 'wait' (it waits; ask due() at the returned slot), or a reason
        due(now_ms) -> [(actor, frame)] to emit now (oldest waiting first, one per slot)
        flush() -> every waiting frame, for the close
    """

    def __init__(self, slot_ms=SLOT_MS, max_ids=MAX_IDS, max_frames=MAX_FRAMES):
        self.slot_ms, self.max_ids, self.max_frames = slot_ms, max_ids, max_frames
        self.next_ms = 0
        self.ids = set()
        self.emitted = 0
        self.dropped = 0
        self.waiting = {}          # id -> (actor, frame, first offered ms); dict order is the order they began waiting

    def _room(self, frame):
        if frame['id'] not in self.ids and len(self.ids) >= self.max_ids:
            return 'at most %d frame ids per attempt' % self.max_ids
        if self.emitted >= self.max_frames:
            return 'at most %d frames per attempt' % self.max_frames
        return None

    def offer(self, now_ms, actor, frame):
        why = self._room(frame)
        if why:
            self.dropped += 1
            return why
        if frame['id'] in self.waiting:          # the newer state replaces the waiting one, which keeps its place
            self.waiting[frame['id']] = (actor, frame, self.waiting[frame['id']][2])
            return 'wait'
        if now_ms >= self.next_ms and not self.waiting:
            self.take(now_ms, frame)
            return 'now'
        self.waiting[frame['id']] = (actor, frame, now_ms)
        return 'wait'

    def take(self, now_ms, frame):
        self.ids.add(frame['id'])
        self.emitted += 1
        self.next_ms = now_ms + self.slot_ms

    def slot(self):
        """The game time at which the next waiting frame may go, or None."""
        return self.next_ms if self.waiting else None

    def due(self, now_ms):
        out = []
        if self.waiting and now_ms >= self.next_ms:
            fid = next(iter(self.waiting))
            actor, frame, _ = self.waiting.pop(fid)
            if self._room(frame) is None:
                self.take(now_ms, frame)
                out.append((actor, frame))
            else:
                self.dropped += 1
        return out

    def flush(self, now_ms):
        out = []
        while self.waiting:
            fid = next(iter(self.waiting))
            actor, frame, _ = self.waiting.pop(fid)
            if self._room(frame) is None:
                self.take(now_ms, frame)
                out.append((actor, frame))
            else:
                self.dropped += 1
        return out
