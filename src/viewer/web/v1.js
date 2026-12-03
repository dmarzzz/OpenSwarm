// v1.js: the viewer on the spec's HTTP API (`openswarm.events/1`, LIVE_API.md draft 4.9) instead of the tap's feed.
// app.js imports this when the page URL has `?api=URL`; every request goes to the same-origin `/v1/*`, which the tap
// forwards to that URL (`osviz serve --api URL`). Nothing here touches the DOM beyond the one status line; the
// state lives in app.js and is fed through window.__viz: ingest, snapshot, setRuns, setArchive, connected.
//
// Flow: /v1/watch (SSE rows) -> focus the newest unsealed row, else the newest sealed one -> GET
// /v1/runs/{rid}/events?since=0 (NDJSON) translated into openswarm.viz/0 and handed to viz.snapshot -> the run's
// /stream resumed with Last-Event-ID = the page head, each event translated and handed to viz.ingest. `gap` or
// `snapshot` on the stream re-fetches the page. The archive picks a sealed row and loads its page as mode "archive".
//
// loadRun(base, rid, name) is the same page-and-translate step against another base: app.js uses it with
// `/archive/v1/archive` when the replay source is the archiver (the tap forwards that prefix with the credential, VW-2),
// so an archived run and a live one go through one translator and replay the same.

const V = 'openswarm.viz/0';
const BASE = '/v1';
const PAGE = 5000;
const SUB = 1000;                 // one source seq fans out to up to SUB viewer events: seq = src.seq * SUB + i
const LIVE_STATES = new Set(['planned', 'booting', 'live', 'sealing']);
const status = (s) => { const el = document.getElementById('run-sub'); if (el) el.textContent = s; };
const log = (...a) => console.log('viz:', ...a);

// ---- translation: one source event (openswarm.events/1) -> zero or more viewer events (openswarm.viz/0)
export class Translator {
  constructor(run, mode = 'live') { this.run = run; this.mode = mode; this.closed = false; this.agents = []; this.build = null; this.deploy = null; }
  base(src, i, kind, fields) {
    const ev = { v: V, seq: (src.seq || 0) * SUB + i, t: src.t, rx: Date.now(), kind, run: this.run, ...fields, mode: this.mode };   // the envelope's mode wins
    if (ev.agent == null) delete ev.agent;
    return ev;
  }
  translate(src) {
    const out = [];
    const emit = (kind, fields = {}) => { out.push(this.base(src, out.length, kind, fields)); };
    const a = src.agent;
    switch (src.kind) {
      case 'run.plan': {
        const names = (src.agents || []).map((x) => x.agent); this.agents = names;
        const policies = {}; for (const x of src.agents || []) if (x.policy != null) policies[x.agent] = x.policy;
        const first = (src.agents || [])[0] || {};
        const host = typeof src.host === 'string' ? { name: src.host } : (src.host || {});   // the envelope's `host` is the name
        emit('host.info', { name: host.name || null, host: host.name || null, ip: host.ip || '', os: host.os || '', ghost: false });
        const sb = src.sandbox || {};
        emit('run.spec', { text: `[sandbox]\nkind = "${sb.kind || ''}"\n[agents]\nclient = "${first.client || ''}"\nmodel = "${first.model || ''}"\n` });
        const w = src.world || {};
        emit('run.created', { world: w.name, seed: w.seed, durationS: w.durationS, agents: names, policies, recordFormat: null, spec: src.spec, live: src.live });
        emit('run.plan', { live: src.live, spec: src.spec, world: w, agents: src.agents, services: src.services, sandbox: src.sandbox, image: src.image, gateway: src.gateway, concurrent: src.concurrent, hostLoad: src.hostLoad });
        if (src.image) emit('image.resolved', { reference: src.image.reference, digest: src.image.digest, runtime: sb.runtime || sb.kind, late: false });
        if (src.gateway) emit('gateway.config', { gatewayMode: src.gateway.mode, models: src.gateway.models || [], perAgent: { usd: src.gateway.usdPerAgent, rpm: src.gateway.rpm }, totalUsd: src.gateway.usdTotal });
        for (const x of src.agents || []) emit('vm.registered', { agent: x.agent, slot: x.slot, model: x.model, client: x.client, policy: x.policy });
        break;
      }
      case 'run.phase': break;   // the viewer derives its own phases from the events below
      case 'svc.state':
        if (src.state === 'up') emit('host.spawned', { proc: src.svc, pid: src.pid });
        else if (src.state === 'exited' || src.state === 'failed') emit('host.exited', { proc: src.svc, failed: src.state === 'failed', code: src.code, signal: src.signal, why: src.why });
        break;
      case 'probe':
        if (a) emit('vm.probe', { agent: a, name: src.name, ok: !!src.ok, detail: src.detail });
        else emit('host.probe', { name: src.name, ok: !!src.ok, detail: src.detail, svc: src.svc });
        break;
      case 'vm.state':
        switch (src.state) {
          case 'registered': emit('vm.registered', { agent: a, slot: src.slot }); break;
          case 'starting': emit(src.ms != null ? 'vm.started' : 'vm.starting', { agent: a, ms: src.ms }); break;
          case 'running': emit('vm.started', { agent: a }); break;
          case 'booted': emit('vm.booted', { agent: a, ms: src.ms }); break;
          case 'ready': emit('vm.ready', { agent: a, ms: src.ms, source: src.claimed_origin }); break;
          case 'stopping': emit('vm.stopping', { agent: a }); break;
          case 'stopped': emit('vm.stopped', { agent: a, ms: src.ms }); break;
          case 'failed': emit('vm.failed', { agent: a, why: src.why }); break;
          default: emit('vm.starting', { agent: a, state: src.state }); break;   // native warm states: on the way up
        }
        break;
      case 'agent.episode':
        if (src.state === 'started') emit('agent.started', { agent: a, n: src.n, ms: src.ms });
        else {  // the episode's end carries the guest's figures (exit, duration, a memory peak whose name follows the guest fact)
          const peakKey = Object.keys(src).find((k) => /peak/i.test(k) && /mem|rss/i.test(k)) || null;
          emit('agent.exited', { agent: a, n: src.n, ms: src.ms, exitCode: src.exit, signal: src.signal, episodes: src.episodes, cpuUs: src.cpuUs, durationMs: src.durationMs, peakMemBytes: src.memoryPeakBytes != null ? src.memoryPeakBytes : (peakKey ? src[peakKey] : null), peakMemKey: src.memoryPeakBytes != null ? 'memoryPeakBytes' : peakKey, oomKills: src.oomKills, why: src.why });
        }
        break;
      case 'agent.done': emit('vm.done', { agent: a, why: src.why }); break;
      case 'agent.survivors': emit('vm.survivors', { agent: a, n: src.n || 0 }); break;
      case 'agent.log': emit('vm.log', { agent: a, line: src.text }); break;
      case 'world.open':
        emit('arena.open', { task: src.task, agents: src.agents != null ? src.agents : this.agents.length, durationS: src.durationS, budget: src.budget, channels: src.channels, params: src.params, move: 'open', gameMs: src.g || 0 });
        break;
      case 'world.act': {
        let body = null;
        if (src.preview) { try { body = JSON.parse(src.preview); } catch (e) { body = null; } }
        if (!body) body = { a: src.verb, preview: src.preview };
        emit('agent.act', { agent: a, seq: (src.src || {}).seq, body, ok: src.ok, why: src.why, gameMs: src.g });
        break;
      }
      case 'world.acts': {  // describes the whole window; the first ACT_PASS acts already arrived as world.act, so emit only the folded remainder
        const total = Object.values(src.agents || {}).reduce((a, verbs) => a + Object.values(verbs || {}).reduce((b, n) => b + n, 0), 0);
        let remaining = src.folded != null ? src.folded : Math.max(0, total - 100);
        outer: for (const [name, verbs] of Object.entries(src.agents || {})) for (const [verb, n] of Object.entries(verbs || {})) for (let i = 0; i < n; i++) { if (remaining-- <= 0) break outer; emit('agent.act', { agent: name, body: { a: verb }, folded: true, gameMs: src.g }); }
        break; }
      case 'world.msg':
        emit('agent.message', { agent: a, to: Array.isArray(src.to) ? src.to : (src.to ? [String(src.to)] : []), channel: src.channel, chars: src.chars, preview: src.preview || '', gameMs: src.g });
        break;
      case 'world.round': emit('arena.post', { type: 'round', move: src.move, round: src.n, gameMs: src.g }); break;
      case 'world.post': emit('arena.post', { type: src.type, move: src.move, agent: a, verb: src.verb, ok: src.ok, why: src.why, gameMs: src.g }); break;
      case 'world.standings':
        for (const r of src.ranks || src.standings || []) emit('agent.score', { agent: r.agent, value: r.score != null ? r.score : r.value, rank: r.rank, gameMs: src.g });
        break;
      case 'world.stats':
        emit('arena.stats', { state: src.state, gameMs: src.g, requestsPerS: src.reqS, actionsPerS: src.actS, actP95Ms: src.actP95Ms, loopLagP95Ms: src.lagP95Ms, waiters: src.waiters });
        break;
      case 'world.closed':
        this.closed = true;
        emit('arena.closed', { state: 'closed', closeReason: src.reason, gameSeconds: src.g != null ? src.g / 1000 : null, unit: src.unit, scale: src.scale, scores: src.scores, ranks: src.ranks, actionsUsed: src.acts, actionsRefused: src.refused, task: src.task });
        break;
      case 'model.call':
        if ((src.phase || src.state) === 'dispatched') emit('gateway.dispatch', { agent: a, model: src.model, call: src.call, usdReserved: src.usdReserved, estIn: src.estIn, estOut: src.estOut });
        else emit('gateway.call', { agent: a, route: src.route, model: src.model, status: src.status, tokensIn: src.tokensIn || 0, tokensOut: src.tokensOut || 0, cached: src.cached || 0, usd: src.usd == null || src.usd === '' ? null : Number(src.usd), basis: src.basis, ms: src.ms, phase: src.phase || src.state, call: src.call });
        break;
      case 'edge.request': emit('edge.request', { agent: a, method: src.method, path: src.path, status: src.status, ms: src.ms }); break;
      case 'edge.rate': {  // describes the whole second; the first 50 arrived as edge.request, so emit only the folded remainder
        const total = Object.values(src.agents || {}).reduce((a, r) => a + ((r || {}).req || 0), 0);
        let remaining = src.folded != null ? src.folded : Math.max(0, total - 50);
        outer2: for (const [name, r] of Object.entries(src.agents || {})) for (let i = 0; i < ((r || {}).req || 0); i++) { if (remaining-- <= 0) break outer2; emit('edge.request', { agent: name, folded: true, p95Ms: r.p95Ms }); }
        break; }
      case 'run.sealed':
        if (!this.closed && src.closeReason) { this.closed = true; emit('arena.closed', { state: 'closed', closeReason: src.closeReason }); }
        if (src.verdict) emit('replay.verdict', { match: !!src.verdict.match, by: src.verdict.by, events: src.verdict.events, inputs: src.verdict.inputs });
        emit('run.sealed', { ok: src.ok, phase: src.phase, why: src.why, closeReason: src.closeReason, wallMs: src.wallMs, startedAtMs: src.startedAtMs, endedAtMs: src.endedAtMs, version: src.version, commit: src.commit, digest: src.digest, overlapped: src.overlapped });
        break;
      case 'build.step':
        if (!this.build) { this.build = { n: 0 }; emit('build.started', { name: src.name, tool: 'cargo' }); }
        if (src.ok == null) { this.build.n++; emit('build.step', { name: src.name, n: this.build.n, crate: src.name, fresh: src.state === 'fresh' }); }
        else { emit('build.finished', { name: src.name, ok: !!src.ok, steps: this.build.n }); this.build = null; }
        break;
      case 'build.message': emit('build.message', { level: src.level, text: src.text }); break;
      case 'deploy.step':
        if (!this.deploy) { this.deploy = true; emit('deploy.started', { name: src.name, host: src.host }); }
        if (src.ok == null) emit('deploy.step', { line: [src.name, src.state].filter(Boolean).join(' '), text: src.text });
        else { emit('deploy.finished', { ok: !!src.ok }); this.deploy = null; }
        break;
      default: break;   // clients ignore kinds they do not know (§5.1)
    }
    return out;
  }
}

// ---- SSE over fetch: EventSource cannot send Last-Event-ID on its first connection, and the resume is the point
async function sse(url, { headers = {}, signal, onOpen, onEvent }) {
  const res = await fetch(url, { headers: { Accept: 'text/event-stream', ...headers }, signal, cache: 'no-store' });
  if (!res.ok || !res.body) throw new Error(`${url} -> ${res.status}`);
  if (onOpen) onOpen(res);
  const reader = res.body.getReader(), dec = new TextDecoder();
  let buf = '', ev = { event: 'message', data: [], id: null };
  const flush = () => { if (ev.data.length) onEvent({ event: ev.event, data: ev.data.join('\n'), id: ev.id }); ev = { event: 'message', data: [], id: null }; };
  for (;;) {
    const { value, done } = await reader.read();
    if (done) break;
    buf += dec.decode(value, { stream: true });
    let nl;
    while ((nl = buf.indexOf('\n')) >= 0) {
      let line = buf.slice(0, nl); buf = buf.slice(nl + 1);
      if (line.endsWith('\r')) line = line.slice(0, -1);
      if (line === '') { flush(); continue; }
      if (line[0] === ':') continue;
      const c = line.indexOf(':'); const field = c < 0 ? line : line.slice(0, c); let val = c < 0 ? '' : line.slice(c + 1); if (val[0] === ' ') val = val.slice(1);
      if (field === 'event') ev.event = val; else if (field === 'data') ev.data.push(val); else if (field === 'id') ev.id = val;
    }
  }
  flush();
}
const sleep = (ms, signal) => new Promise((r) => { const t = setTimeout(r, ms); if (signal) signal.addEventListener('abort', () => { clearTimeout(t); r(); }, { once: true }); });

// ---- pages: GET /events?since= until a page comes back short
async function fetchEvents(rid, since = 0, signal, base = BASE) {
  const all = []; let head = since;
  for (;;) {
    const res = await fetch(`${base}/runs/${encodeURIComponent(rid)}/events?since=${head}`, { signal, cache: 'no-store' });
    if (res.status === 202) { await sleep(1000, signal); continue; }   // an imported run's log is being built
    if (!res.ok) throw new Error(`events ${rid} -> ${res.status}`);
    const text = await res.text(); let n = 0;
    for (const line of text.split('\n')) {
      if (!line.trim()) continue;
      let e; try { e = JSON.parse(line); } catch (err) { continue; }
      if (!e || !e.kind || e.seq == null) continue;   // a schema line on a page head is not an event
      all.push(e); n++; if (e.seq > head) head = e.seq;
    }
    const xh = +res.headers.get('X-Head'); if (xh && xh > head && n === 0) head = xh;
    if (n < PAGE) break;
  }
  return { events: all, head };
}
// one recorded run from `base` (`/v1` for the local provider, `/archive/v1/archive` for the archiver), as viewer events
export async function loadRun(base, rid, name, mode = 'archive', signal) {
  const { events } = await fetchEvents(rid, 0, signal, base);
  const tr = new Translator(name || rid, mode); const out = [];
  for (const e of events) for (const v of tr.translate(e)) out.push(v);
  return out;
}

// ---- the driver
export function start(api, viz) {
  const D = { api, rows: new Map(), focus: null, cursor: 0, tr: null, streamAbort: null, connected: false, pageOk: false, fresh: true };
  window.__v1 = D;
  log('v1 feed via', BASE, 'upstream', api, 'at', Math.round(performance.now()), 'ms');

  const rowKey = (r) => r.started || r.sealed || 0;
  function pickFocus() {
    const rows = [...D.rows.values()];
    const live = rows.filter((r) => LIVE_STATES.has(r.state) && r.live !== false).sort((x, y) => rowKey(y) - rowKey(x));
    if (live.length) return live[0];
    const done = rows.filter((r) => r.state === 'sealed' || r.state === 'failed').sort((x, y) => (y.sealed || rowKey(y)) - (x.sealed || rowKey(x)));
    return done[0] || null;
  }
  function archiveRows() {
    return [...D.rows.values()].filter((r) => r.state === 'sealed' || r.state === 'failed').map((r) => ({
      name: r.name, path: r.rid, rid: r.rid, world: r.world, agents: r.agents, ok: r.ok, closeReason: r.closeReason, acts: r.acts, calls: r.calls, usd: r.usd, wallMs: r.wallMs, startedAtMs: r.started, client: r.client, model: r.model, digest: r.digest }));
  }
  function setConnected(on) { if (D.connected !== on) { D.connected = on; viz.connected(on); } }

  // the focused run: page, snapshot, then the stream resumed from the page head
  async function focusRun(row) {
    if (D.streamAbort) D.streamAbort.abort();
    const ac = D.streamAbort = new AbortController();
    D.focus = row.rid; D.cursor = 0; D.pageOk = false; D.tr = new Translator(row.name, 'live');
    log('focus', row.name, row.state);
    streamLoop(row, ac.signal);
  }
  async function loadPage(signal) {
    const { events, head } = await fetchEvents(D.focus, 0, signal);
    if (signal.aborted) return;
    D.tr = new Translator(D.tr.run, 'live');
    const out = []; for (const e of events) for (const v of D.tr.translate(e)) out.push(v);
    D.cursor = head; D.pageOk = true;
    viz.snapshot(out);
    log('snapshot', D.tr.run, events.length, 'events ->', out.length, 'head', head, 'at', Math.round(performance.now()), 'ms');
  }
  async function streamLoop(row, signal) {
    let backoff = 1000;
    while (!signal.aborted) {
      if (!D.pageOk) {   // the page first: the stream resumes from its head, so a failed page is retried, not streamed around
        try { await loadPage(signal); } catch (e) { if (signal.aborted) return; log('page', row.name, 'failed:', e.message || e); status('v1 feed: ' + (e.message || e)); await sleep(backoff, signal); backoff = Math.min(backoff * 2, 10000); continue; }
        if (signal.aborted) return;
      }
      try {
        await sse(`${BASE}/runs/${encodeURIComponent(row.rid)}/stream`, {
          headers: { 'Last-Event-ID': String(D.cursor) }, signal,
          onOpen: () => { backoff = 1000; },
          onEvent: async (m) => {
            if (m.event === 'hello') return;
            if (m.event === 'gap' || m.event === 'snapshot') { log(m.event, 'on', row.name, '-> refetch'); try { await loadPage(signal); } catch (e) { status('v1 feed: ' + (e.message || e)); } return; }
            let e; try { e = JSON.parse(m.data); } catch (err) { return; }
            if (!e || e.seq == null) return;
            if (e.seq <= D.cursor) return;   // already on the page
            D.cursor = e.seq;
            for (const v of D.tr.translate(e)) viz.ingest(v);
          },
        });
      } catch (e) { if (!signal.aborted) log('stream', row.name, 'dropped:', e.message || e); }
      if (signal.aborted) return;
      if (D.rows.get(row.rid) && !LIVE_STATES.has(D.rows.get(row.rid).state)) {
        // a sealed run's stream closes once it has ended; nothing more will come, so do not hammer the host
        await sleep(15000, signal); continue;
      }
      await sleep(backoff, signal); backoff = Math.min(backoff * 2, 10000);
    }
  }

  // the watch: rows, then changes; a reconnect starts over with the current rows (§3.3)
  async function watchLoop() {
    let backoff = 1000;
    for (;;) {
      try {
        await sse(`${BASE}/watch`, {
          onOpen: () => { backoff = 1000; D.fresh = true; setConnected(true); loadHost(); },
          onEvent: (m) => {
            let r; try { r = JSON.parse(m.data); } catch (e) { return; }
            if (!r || !r.rid) return;
            if (D.fresh) { D.rows.clear(); D.fresh = false; }   // a reconnect starts over with the current rows (§3.3); a restarted host may re-mint a live run's rid
            if (m.event === 'row') { const have = D.rows.get(r.rid); if (!have || (r.rev || 0) >= (have.rev || 0)) D.rows.set(r.rid, r); }
            else if (m.event === 'left') { const have = D.rows.get(r.rid); if (have && r.state) have.state = r.state; }
            else return;
            clearTimeout(rowsTimer); rowsTimer = setTimeout(() => viz.setRuns(archiveRows()), 120);
            refocus();
          },
        });
      } catch (e) { log('watch dropped:', e.message || e); }
      setConnected(false);
      await sleep(backoff); backoff = Math.min(backoff * 2, 10000);
    }
  }
  let refocusTimer = null, rowsTimer = null;
  function refocus() {   // the watch opens with every row in a burst: pick once it settles, then on each change
    clearTimeout(refocusTimer);
    refocusTimer = setTimeout(() => { const want = pickFocus(); if (want && want.rid !== D.focus) focusRun(want); }, 250);
  }

  window.__archiveLoader = async (rid) => {
    const row = D.rows.get(rid) || [...D.rows.values()].find((r) => r.name === rid);
    const out = await loadRun(BASE, row ? row.rid : rid, row ? row.name : rid, 'archive');
    viz.setArchive(out, row ? row.name : rid);
    return out;
  };

  // the host's own description (profile, name): once, and again on every reconnect of the watch
  async function loadHost() { try { const r = await fetch(`${BASE}/host`, { cache: 'no-store' }); if (!r.ok) return; const h = await r.json(); D.host = h; viz.hostInfo({ profile: h.profile || null, hostId: h.hostId || null, name: h.name || null, securityAccepted: h.securityAccepted }); } catch (e) { log('host:', e.message || e); } }
  loadHost();
  watchLoop();
  return D;
}
