// hud.js (UI-0001): the four places, shared by the 3D page and the text page. app.js reduces events into S and calls
// renderHud(ctx) after every render; everything here is a function of that state. The header says what this is; the
// timeline says where the run is (and is the transport in a replay); the stage panel says what is happening in this
// stage; the details drawer holds the rest. Only fields the feed sends are drawn: a missing value is left out.
const $ = (id) => document.getElementById(id);
const esc = (s) => String(s ?? '').replace(/[&<>"]/g, (c) => ({ '&': '&amp;', '<': '&lt;', '>': '&gt;', '"': '&quot;' }[c]));
const mmss = (ms) => { const s = Math.max(0, Math.floor((ms || 0) / 1000)); const h = Math.floor(s / 3600); const m = Math.floor(s / 60) % 60; const x = `${String(m).padStart(2, '0')}:${String(s % 60).padStart(2, '0')}`; return h ? `${h}:${x}` : x; };
const ago = (ms) => { const s = Math.max(0, ms / 1000); return s < 90 ? Math.round(s) + ' s ago' : s < 5400 ? Math.round(s / 60) + ' min ago' : s < 172800 ? Math.round(s / 3600) + ' h ago' : Math.round(s / 86400) + ' d ago'; };
const dur = (ms) => { const s = Math.round((ms || 0) / 1000); return s < 90 ? s + ' s' : s < 5400 ? Math.floor(s / 60) + ' min ' + (s % 60) + ' s' : Math.floor(s / 3600) + ' h ' + Math.round((s % 3600) / 60) + ' m'; };
const when = (ms) => { if (!ms) return ''; const d = new Date(ms); return d.toLocaleString('en-GB', { day: 'numeric', month: 'short', hour: '2-digit', minute: '2-digit' }); };
const usd = (x) => { const v = Number(x); return x == null || x === '' || !Number.isFinite(v) ? '' : '$' + (v >= 100 ? v.toFixed(0) : v >= 1 ? v.toFixed(2) : v.toFixed(3)); };   // the API may send numbers as strings
const num = (v) => v == null ? '' : Number(v).toLocaleString();
const score = (n) => Math.abs(n) >= 1000 ? Math.round(n).toLocaleString() : String(Math.round(n * 10) / 10);

// ---- the stage: viewer words over the record (LIVE_API run.phase + build/deploy), never new phases
export const WORD = { nosignal: 'NO SIGNAL', awaiting: 'AWAITING RUN', preparing: 'PREPARING', services: 'STARTING', agents: 'STARTING', playing: 'PLAYING', sealing: 'SEALING', sealed: 'SEALED', failed: 'FAILED', archive: 'REPLAY', loading: 'LOADING' };
const TALLY = { nosignal: ['no signal', 'fault'], awaiting: ['standby', 'standby'], preparing: ['cueing', 'cue'], services: ['cueing', 'cue'], agents: ['cueing', 'cue'],
  playing: ['on air', 'onair'], sealing: ['off air', 'off'], sealed: ['off air', 'done'], failed: ['off air', 'fault'] };
const RANK = ['absent', 'starting', 'booted', 'ready', 'playing', 'done', 'failed'];
export function deriveStage(c) {
  const S = c.S;
  if (c.mode === 'replay' && c.loading) return 'loading';
  if (c.mode === 'replay' && !c.replayRun) return 'archive';
  if (c.mode === 'live' && !c.connected) return 'nosignal';
  const building = (S.build && S.build.ok == null) || (S.deploy && S.deploy.ok == null);
  if (!S.run || (c.mode === 'live' && S.spunDown)) return building ? 'preparing' : 'awaiting';
  if (S.sealed) return S.sealed.ok === false ? 'failed' : 'sealed';
  if (S.phase && S.phase.fail) return 'failed';
  if (S.arena.state === 'closed' || S.replay) return 'sealing';
  if (S.arena.state === 'open') return 'playing';
  const started = S.order.some((n) => (S.agents[n] || {}).state && S.agents[n].state !== 'absent');
  if (started) return 'agents';
  if (Object.keys(S.hosts || {}).length) return 'services';
  return 'preparing';
}
// the five stages of the strip and timeline; FAILED sits on the one it failed in
export const STRIP = [['preparing', 'prep'], ['starting', 'start'], ['playing', 'play'], ['sealing', 'seal'], ['sealed', 'sealed']];
const AT = { preparing: 0, services: 1, agents: 1, playing: 2, sealing: 3, sealed: 4 };
export function agentMode(S, name, now) {
  const a = S.agents[name]; if (!a) return 'dot';
  if (a.state === 'failed') return 'failed';
  if (a.state === 'done') return 'done';
  if (a.state === 'ready' || a.state === 'playing') return a.lastAct && now - a.lastAct < 700 ? 'act' : 'ready';
  if (a.state === 'starting' || a.state === 'booted') return 'boot';
  return 'dot';
}
// services: up when the record says so (host.spawned) or the run implies it
export function serviceMode(S, name, stage) {
  if (!S.run || ['preparing', 'awaiting', 'nosignal', 'archive'].includes(stage)) return 'none';
  const proc = S.hosts || {};
  const up = proc[name] === true || (name === 'world' && (S.arena.state !== 'waiting' || proc.arena)) || (name === 'gateway' && !!S.gateway) || (name === 'witness' && !!S.replay) || (stage !== 'services' && stage !== 'preparing');
  if (proc[name] === false && !S.sealed) return 'down';
  if (stage === 'sealed' || stage === 'failed') return 'done';
  if (!up) return stage === 'services' ? 'forming' : 'none';
  if (stage === 'playing' && name === 'world') return 'lit';
  if (stage === 'sealing' && name === 'witness') return 'lit';
  return 'up';
}
export function ridOf(S) { return (S.plan && (S.plan.rid || S.plan.runId)) || (S.run && S.run.rid) || null; }
// any long id (a ULID, an imp-<digest>, a long run directory name) as its head … tail; the full id is the title
export const shortId = (s) => { s = String(s || ''); return s.length > 14 ? s.slice(0, 6) + '…' + s.slice(-4) : s; };
const shortRid = (rid, name) => shortId(rid || name || '');
// a world as its name: specs carry a path to the world file ("…/src/worlds/pixels/world/task.py:Pixels", "<path>:Pixels")
export const worldName = (w) => { w = String(w || ''); if (!w) return ''; const m = w.match(/worlds\/([^/]+)\//); if (m) return m[1];
  if (w.includes(':')) return w.split(':').pop().toLowerCase(); return w.split('/').pop().replace(/\.py$/, ''); };

// ---- facts: a label above a value; anything with a source links to it
export function factsHtml(list, cls = '') {
  return `<dl class="facts ${cls}">` + list.filter((f) => f && f[1] !== '' && f[1] != null).map(([k, v, href, title]) => `<div><dt>${esc(k)}</dt><dd${title ? ` title="${esc(title)}"` : ''}>${href ? `<a href="${esc(href)}" target="_blank" rel="noopener">${v}</a>` : v}</dd></div>`).join('') + '</dl>';
}
// what the tap is connected to (/api/where): a remote host over ssh, a live API, or this machine
let WHERE = null; fetch('/api/where', { cache: 'no-store' }).then((r) => r.json()).then((w) => { WHERE = w; }).catch(() => {});
const whereText = () => !WHERE || !WHERE.kind ? '' : WHERE.kind === 'ssh' ? WHERE.ip : WHERE.name || '';
const viaText = () => !WHERE || !WHERE.kind ? '' : WHERE.kind === 'ssh' ? 'ssh mirror' : WHERE.kind === 'api' ? 'live API' : 'run folder';
// the live run's machine is where the tap is connected; a replayed run names its own host
const machineName = (S, live = true) => { const n = S.host && (S.host.name || S.host.host); if (live && WHERE && WHERE.kind === 'ssh') return WHERE.ip; return n || (live && WHERE && WHERE.name) || null; };
function headerFacts(c, stage) {
  const S = c.S, m = machineName(S, c.mode !== 'replay');
  if (stage === 'nosignal') return [['connected to', esc(whereText() || m || 'this host')], ['last heard', c.lastLiveAt ? ago(Date.now() - c.lastLiveAt) : '']];
  if (stage === 'awaiting') return [['connected to', esc(whereText() || m || '')], ['via', viaText()], ['state', c.connected ? 'ready' : '']];
  if (stage === 'loading') { const r = c.loading; return [['run', esc(shortId(r.rid || r.name)), null, r.rid || r.name], ['world', esc(worldName(r.world) || '')], ['agents', r.agents != null ? String(r.agents) : '']]; }
  if (stage === 'archive') return [['source', c.source === 'archive' ? 'archive' : 'this machine'], ['runs', c.runs ? String(c.runs.length) : '']];
  if (!c.hasRun) return [['machine', esc(m || '')]];
  const rid = ridOf(S);
  const f = [['run', esc(shortRid(rid, S.run.name)), null, rid || S.run.name], ['machine', esc(m || '')], ['agents', String(S.order.length)]];
  if (c.mode === 'replay' && S.run.t) f.push(['recorded', esc(when(S.run.t))]);
  if (c.focus) f.push(['following', `${esc(c.focus)} <a href="#" data-act="unfollow">← back</a>`]);
  return f;
}

// ---- the stage panel: what is happening in this stage, and nothing else
function standings(S, n = 3) {
  const scored = S.order.map((x) => S.agents[x]).filter((a) => a && a.score).sort((x, y) => y.score - x.score).slice(0, n);
  if (!scored.length) return '';
  const top = Math.max(...scored.map((a) => Math.abs(a.score))) || 1;
  return '<ol class="stand">' + scored.map((a, i) => `<li data-agent="${esc(a.name)}"><span class="r">${i + 1}</span><span class="n">${esc(a.name)}</span><span class="bar"><i style="width:${Math.max(0, a.score / top * 100).toFixed(0)}%"></i></span><b>${score(a.score)}</b></li>`).join('') + '</ol>';
}
const step = (cls, what, more = '') => `<li class="${cls}"><i></i><span>${esc(what)}</span><em>${esc(more)}</em></li>`;
const head = (k, v) => `<header><span class="k">${esc(k)}</span><span class="v">${esc(v)}</span></header>`;
export function panelHtml(c, stage) {
  const S = c.S, n = S.order.length;
  if (stage === 'preparing') {
    const b = S.build, d = S.deploy, rows = [];
    if (b) { rows.push(step(b.ok === true ? 'ok' : b.ok === false ? 'bad' : 'now', 'build ' + (b.name || 'openswarm'), b.ok == null ? `${b.n || 0} crates` : b.ok ? 'ok' : 'failed')); }
    if (d) { rows.push(step(d.ok === true ? 'ok' : d.ok === false ? 'bad' : 'now', 'deploy' + (d.host ? ' to ' + d.host : ''), d.ok == null ? ((d.steps.slice(-1)[0] || {}).text || 'running').slice(0, 40) : d.ok ? 'ok' : 'failed')); }
    if (S.plan && c.hasRun) rows.push(step('ok', 'plan', `${(S.plan.agents || []).length || n} agents`));
    if (c.hasRun) rows.push(step('now', 'start host'));
    return rows.length ? head('build and deploy', b && b.ok == null ? 'building' : d && d.ok == null ? 'deploying' : 'planned') + '<ol class="steps">' + rows.join('') + '</ol>' : '';
  }
  if (stage === 'services') {
    const names = [...new Set([...Object.keys(S.hosts || {}), 'gateway', 'world'])].filter((p) => p !== 'record' && p !== 'orchestrator');
    const up = names.filter((p) => S.hosts[p]).length;
    return head('services', `${up} of ${names.length} up`) + '<ol class="steps">' + names.map((p) => step(S.hosts[p] === true ? 'ok' : S.hosts[p] === false ? 'bad' : 'now', p, S.hosts[p] === true ? 'up' : S.hosts[p] === false ? 'exited' : 'starting')).join('') + '</ol>';
  }
  if (stage === 'agents') {
    const st = S.order.map((x) => (S.agents[x] || {}).state || 'absent');
    const ready = st.filter((x) => x === 'ready' || x === 'playing').length, boot = st.filter((x) => x === 'starting' || x === 'booted').length, failed = st.filter((x) => x === 'failed').length;
    const rms = S.order.map((x) => (S.agents[x] || {}).readyMs).filter((x) => x != null).sort((a, b) => a - b);
    return head('agents', `${ready} of ${n} ready`) + factsHtml([['ready', String(ready)], ['booting', String(boot)], ['not started', String(n - ready - boot - failed)], failed ? ['failed', String(failed)] : null, rms.length ? ['ready p50', (rms[Math.floor(rms.length / 2)] / 1000).toFixed(1) + ' s'] : null].filter(Boolean)) +
      '<div class="mini">' + st.map((x) => `<i class="${x === 'ready' || x === 'playing' ? 'ready' : x === 'starting' || x === 'booted' ? 'boot' : x === 'failed' ? 'bad' : ''}"></i>`).join('') + '</div>';
  }
  const world = S.run && S.run.world ? worldName(S.run.world) : 'world';
  const round = S.arena.round != null ? `round ${S.arena.round}${S.arena.rounds ? ' of ' + S.arena.rounds : ''}` : '';
  const clock = S.run && S.run.durationS ? `${mmss(c.gameMs)} of ${mmss(S.run.durationS * 1000)}` : mmss(c.gameMs);
  if (stage === 'playing') return head('world', world) + factsHtml([['game clock', clock], round ? ['round', round.replace(/^round /, '')] : null, ...(S.arena.roundStats || []).slice(0, 2).map(([k, v]) => [k, typeof v === 'number' ? (Number.isInteger(v) ? num(v) : v.toFixed(2)) : String(v)])].filter(Boolean)) + standings(S);
  if (stage === 'sealing') return head('world', world) + factsHtml([['closed', S.arena.closeReason || 'yes']]) +
    factsHtml([['replay check', S.replay ? (S.replay.match ? 'match' : 'mismatch') : 'running'], S.replay && S.replay.events != null ? ['events checked', num(S.replay.events)] : null].filter(Boolean)) + standings(S);
  if (stage === 'sealed' || stage === 'failed') {
    const s = S.sealed || {}, scored = S.order.map((x) => S.agents[x]).filter((a) => a && a.score).sort((x, y) => y.score - x.score);
    const v = stage === 'failed' ? 'failed' : scored[0] ? scored[0].name + ' wins' : (S.arena.closeReason || 'sealed');
    return head(stage === 'failed' ? 'result' : 'result', v) + standings(S) + factsHtml([
      stage === 'failed' && s.why && s.why !== 'failed' ? ['why', esc(s.why)] : null, s.wallMs ? ['wall time', dur(s.wallMs)] : null, n && S.counters.priced && S.counters.usd ? ['spend per agent', usd(S.counters.usd / n)] : null,
      S.replay ? ['replay check', S.replay.match ? 'all events match' : 'mismatch'] : null,
      s.digest ? ['seal', esc(String(s.digest).replace('sha256:', '').slice(0, 8)), null, s.digest] : s.commit ? ['openswarm', esc(String(s.commit).slice(0, 7))] : null].filter(Boolean)) +
      (c.mode === 'live' && c.spinLeft != null ? `<div class="link"><a href="#" data-act="replay-last">replay ›</a><span>recharging in ${mmss(c.spinLeft)}</span></div>` : '');
  }
  return '';
}

// ---- the timeline: the run's stages as segments; the stage indicator live, the transport in a replay
const KINDS = { prep: ['build.started', 'deploy.started', 'run.plan', 'run.created'], start: ['host.spawned', 'vm.starting', 'vm.started'], play: ['arena.open'], seal: ['arena.closed'], sealed: ['run.sealed'] };
function bounds(events, S, live) {   // first time each stage begins, from the events of this run (live: when the feed received them)
  if (!events || !events.length) return null;
  const T = (e) => (live ? e.rx || e.t : e.t);
  let iRun = -1; for (let i = events.length - 1; i >= 0; i--) if (events[i].kind === 'run.created' && (!S.run || events[i].run === S.run.name)) { iRun = i; break; }
  if (iRun < 0) return null;
  const tRun = T(events[iRun]); let i0 = iRun;
  for (let i = iRun - 1; i >= 0 && i > iRun - 4000; i--) { const e = events[i]; if ((e.kind === 'build.started' || e.kind === 'deploy.started') && tRun - T(e) < 30 * 60000) i0 = i; }
  const b = { prep: T(events[i0]) };
  for (let i = i0; i < events.length; i++) { const e = events[i]; if (S.run && e.run && e.run !== S.run.name && e.kind === 'run.created') break;
    for (const k of ['start', 'play', 'seal', 'sealed']) if (b[k] == null && KINDS[k].includes(e.kind) && T(e)) b[k] = T(e); }
  return b;
}
export function timelineModel(c) {
  const S = c.S; if (!c.hasRun) return null;
  const replay = c.mode === 'replay';
  const b = bounds(replay ? c.archive : c.live, S, !replay); if (!b) return null;
  const now = replay ? c.pos : Date.now();
  const order = ['prep', 'start', 'play', 'seal', 'sealed'];
  const playLen = S.run.durationS ? S.run.durationS * 1000 : null;
  const segs = order.slice(0, 4).map((k, i) => {
    const t0 = b[k], t1 = b[order[i + 1]];
    const known = t0 != null && t1 != null;
    const len = known ? t1 - t0 : (t0 != null ? Math.max(0, now - t0) : null);
    const expect = k === 'play' && playLen ? playLen : null;
    return { key: k, name: STRIP[i][0], t0, t1, known, len, weight: Math.max(known ? t1 - t0 : expect || (t0 != null ? Math.max(1, now - t0) : 1), 1) };
  });
  return { segs, sealed: b.sealed, b, now, start: b.prep, end: b.sealed || (replay && c.span ? c.span.end : null) };
}
export function timelineHtml(c, stage) {
  const S = c.S, m = timelineModel(c); if (!m) return '';
  const replay = c.mode === 'replay', at = stage === 'failed' ? -1 : AT[stage] ?? 0;
  const curK = m.segs.findLastIndex ? m.segs.findLastIndex((s) => s.t0 != null && s.t0 <= m.now) : m.segs.reduce((a, s, i) => (s.t0 != null && s.t0 <= m.now ? i : a), -1);
  const html = m.segs.map((s, i) => {
    const idx = stage === 'sealed' || stage === 'failed' ? (m.sealed && m.now >= m.sealed ? 99 : curK) : curK;
    const state = i < idx ? 'done' : i === idx ? 'now' : replay ? 'ahead' : 'next';
    const fill = state === 'done' ? 100 : state === 'now' && s.t0 != null ? Math.max(0, Math.min(100, (m.now - s.t0) / s.weight * 100)) : 0;
    const len = state === 'now' && s.known ? mmss(s.len) : state === 'now' && s.key === 'play' && S.run.durationS ? mmss(S.run.durationS * 1000) : '';
    const failed = stage === 'failed' && i === Math.max(0, curK) ? ' failed' : '';
    return `<div class="seg ${s.key} ${state}${failed}" style="flex:${(s.weight / 1000).toFixed(2)} 1 0" data-t0="${s.t0 ?? ''}" data-t1="${s.t1 ?? ''}"><div class="name">${s.name}<span>${len}</span></div><div class="bar"><i style="width:${fill.toFixed(1)}%"></i>${state === 'now' ? `<b style="left:${fill.toFixed(1)}%"></b>` : ''}</div></div>`;
  }).join('') + `<div class="seg sealed ${m.sealed && m.now >= m.sealed ? 'now' : 'next'}${stage === 'failed' ? ' failed' : ''}" style="flex:0 0 auto"><div class="name">${stage === 'failed' ? 'failed' : 'sealed'}</div><div class="bar"><i style="width:${m.sealed && m.now >= m.sealed ? 100 : 0}%"></i></div></div>`;
  const total = m.end ? m.end - m.start : null;
  const clock = replay ? ['replay time', `${mmss(m.now - m.start)}${total ? ` <span>of ${mmss(total)}</span>` : ''}`] : m.sealed ? ['wall time', mmss(m.sealed - m.start)] : ['run time', mmss(m.now - m.start)];
  const btns = replay ? `<div class="btns"><button type="button" data-act="play">${c.player && !c.player.paused ? 'pause' : c.player ? 'resume' : 'play'}<kbd>p</kbd></button><button type="button" data-act="speed">${c.speed}×</button></div>` : '';
  return btns + `<div class="track"${replay ? ' data-scrub="1"' : ''}>${html}</div>` + factsHtml([clock], 'clock');
}
function lastRunHtml(c) {
  const S = c.S, listed = S.run && S.sealed ? (c.runs || []).find((x) => x.name === S.run.name) : null;
  const cur = listed && S.sealed ? { ...listed, ok: listed.ok ?? S.sealed.ok, wallMs: listed.wallMs || S.sealed.wallMs } : listed;   // the runs list may not carry the result yet
  const r = cur || (S.run && S.sealed ? { name: S.run.name, world: S.run.world, agents: S.order.length, wallMs: S.sealed.wallMs, ok: S.sealed.ok, closeReason: S.arena.closeReason, startedAtMs: S.run.t, rid: ridOf(S) } : null)
    || (c.runs || []).slice().sort((a, b) => (b.startedAtMs || 0) - (a.startedAtMs || 0))[0];
  if (!r) return '';
  return '<div class="k">last run</div>' + factsHtml([['run', esc(shortId(r.rid || r.name)), null, r.rid || r.name], ['world', esc(worldName(r.world) || '')], ['agents', r.agents != null ? String(r.agents) : ''],
    ['wall time', r.wallMs ? dur(r.wallMs) : ''], ['result', r.ok == null ? '' : r.ok ? esc(r.closeReason || 'sealed') : `<span class="bad">failed</span>`], ['started', r.startedAtMs ? ago(Date.now() - r.startedAtMs) : '']]) +
    (r.path ? `<div class="link"><a href="#" data-act="replay-run" data-path="${esc(r.path)}">replay ›</a></div>` : '<div class="link"><a href="#" data-act="replay-last">replay ›</a></div>');
}

// ---- details: everything you might drill into
export function drawerHtml(c) {
  const S = c.S, sec = (k, body) => body ? `<section><h3>${k}</h3>${body}</section>` : '';
  const rid = ridOf(S), sb = (S.plan && S.plan.sandbox) || {}, sp = S.spec || {};
  const archived = rid && c.source === 'archive' && c.mode === 'replay';
  const runFacts = c.hasRun ? factsHtml([['run', esc(rid || S.run.name), archived ? `${c.archiveBase}/runs/${encodeURIComponent(rid)}` : null], rid ? ['name', esc(S.run.name)] : null,
    ['agent harness', esc(sp.client || '')], ['model', esc(sp.model || '')], ['world', esc(worldName(S.run.world) || '')], ['seed', S.run.seed != null ? String(S.run.seed) : ''],
    ['models', esc(((S.gateway || {}).models || []).join(', '))], ['budget', S.gateway && S.gateway.perAgent && S.gateway.perAgent.usd != null ? usd(S.gateway.perAgent.usd) + ' per agent' : ''],
    ['image', esc(S.image ? (S.image.reference || '') : '')], ['openswarm', esc(S.sealed && S.sealed.commit ? String(S.sealed.commit).slice(0, 12) : '')],
    ['started', S.run.t ? esc(when(S.run.t)) : '']].filter(Boolean), 'list') : '';
  const h = S.host || {};
  const machine = factsHtml([['name', esc(machineName(S, c.mode !== 'replay') || '')], ['ip', esc(h.ip || '')], ['os', esc(h.os || '')], ['sandbox', esc(sb.kind || sp.sandbox || '')], ['runtime', esc(sb.runtime || '')],
    ['cpus per vm', sb.cpus != null ? String(sb.cpus) : ''], ['memory per vm', sb.memoryMib ? sb.memoryMib + ' MiB' : '']], 'list');
  // the counters are the run's totals (web/app.js adoptTotals); spend is "unpriced" until a gateway row carries a price
  const k = S.counters, spend = k.priced ? usd(k.usd) : k.calls ? 'unpriced' : '';
  const moment = c.hasRun ? factsHtml([['actions', num(k.acts)], ['model calls', num(k.calls)], ['spend', spend], ['tokens in', k.calls ? num(k.tokIn) : ''], ['tokens out', k.calls ? num(k.tokOut) : ''],
    k.cached ? ['tokens cached', num(k.cached)] : null, ['act p95', S.stats && S.stats.actP95Ms ? Math.round(S.stats.actP95Ms) + ' ms' : ''], ['in flight', k.dispatched ? num(k.inflight || 0) + ' requests' : ''], ['messages', k.messages ? num(k.messages) : '']].filter(Boolean), 'grid') : '';
  return { run: runFacts, machine, moment };
}

// ---- the page: called after every render
let lastDrawer = '', bound = false;
export function renderHud(c) {
  // a run counts once it is here and until it spins down (live); a sealed, spun-down run is only the last run
  c.hasRun = !!c.S.run && !(c.mode === 'live' && c.S.spunDown);
  const stage = deriveStage(c); c.stage = stage;
  const body = document.body, run = c.hasRun && stage !== 'awaiting' && stage !== 'nosignal' && stage !== 'archive';
  for (const k of Object.keys(WORD)) body.classList.toggle('st-' + k, k === stage);
  body.classList.toggle('run', run); body.classList.toggle('replay', c.mode === 'replay'); body.classList.toggle('archive', stage === 'archive');
  const [tw, tk] = c.mode === 'replay' ? (stage === 'archive' ? ['replay', 'replay'] : [c.player && c.player.paused ? 'paused' : `replay ${c.speed}×`, 'replay']) : TALLY[stage] || ['', ''];
  const tally = $('tally'); if (tally) { tally.dataset.k = tk; tally.querySelector('span').textContent = tw; }
  const word = stage === 'archive' ? 'PAST RUNS' : WORD[stage];
  if ($('word')) $('word').textContent = word;
  document.title = (c.mode === 'replay' ? 'replay · ' : stage === 'playing' ? '● on air · ' : '') + word.toLowerCase() + ' · openswarm';
  if ($('facts')) $('facts').innerHTML = factsHtml(headerFacts(c, stage));
  const pan = $('panel'); if (pan) { const h = panelHtml(c, stage); if (pan.dataset.h !== h) { pan.innerHTML = h; pan.dataset.h = h; } }
  const tl = $('tl'); if (tl) { const h = run ? timelineHtml(c, stage) : stage === 'awaiting' ? lastRunHtml(c) : stage === 'loading' ? '<div class="loadbar" role="progressbar" aria-label="loading the run"><i></i></div>' : ''; if (tl.dataset.h !== h) { tl.innerHTML = h; tl.dataset.h = h; } }
  const d = drawerHtml(c); const dh = d.run + d.machine + d.moment;
  if (dh !== lastDrawer) { lastDrawer = dh; for (const k of ['run', 'machine', 'moment']) { const el = $('d-' + k); if (el) { el.innerHTML = d[k]; el.closest('section').classList.toggle('empty', !d[k] || !/<dd/.test(d[k])); } } }
  const sb = $('status'); if (sb && !body.classList.contains('textpage')) document.documentElement.style.setProperty('--status-b', Math.round(sb.getBoundingClientRect().bottom) + 'px');
  if (!bound) bind(c.api);
  return stage;
}
function bind(api) {
  bound = true;
  document.addEventListener('pointerdown', (e) => {   // the transport's buttons act on press: the timeline is redrawn every tick
    const a = e.target.closest('#tl [data-act]'); if (!a || e.button !== 0) return; e.preventDefault();
    if (a.dataset.act === 'play') api.replay(); else if (a.dataset.act === 'speed') api.speed();
  });
  document.addEventListener('click', (e) => {
    const a = e.target.closest('[data-act]'); if (!a) return; if (a.closest('#tl')) { e.preventDefault(); return; }
    const act = a.dataset.act; e.preventDefault();
    if (act === 'play') api.replay(); else if (act === 'speed') api.speed();
    else if (act === 'details') toggleDetails();
    else if (act === 'replay-run') api.selectRun(a.dataset.path);
    else if (act === 'replay-last') api.replayLast();
    else if (act === 'unfollow') api.unfollow();
  });
  document.addEventListener('click', (e) => { const li = e.target.closest('.stand li[data-agent]'); if (li) api.focusAgent(li.dataset.agent); });
  // scrubbing: the track is piecewise (each stage's own width), so a position maps back through the segment under it
  let drag = false;
  const seekAt = (e) => { const tr = document.querySelector('#tl .track[data-scrub]'); if (!tr) return; const segs = [...tr.querySelectorAll('.seg')];
    for (const s of segs) { const r = s.getBoundingClientRect(); if (e.clientX <= r.right || s === segs[segs.length - 1]) { const f = Math.max(0, Math.min(1, (e.clientX - r.left) / Math.max(1, r.width)));
      const t0 = +s.dataset.t0 || 0, t1 = +s.dataset.t1 || 0; if (t0 && t1) api.seekTime(t0 + f * (t1 - t0)); else if (t0) api.seekTime(t0); else api.seekEnd(); return; } } };
  document.addEventListener('pointerdown', (e) => { if (!e.target.closest('#tl .track[data-scrub]')) return; drag = true; e.preventDefault(); seekAt(e); });
  document.addEventListener('pointerup', (e) => { if (drag) { drag = false; seekAt(e); } });
  addEventListener('keydown', (e) => { if (e.target.tagName === 'INPUT' || e.target.tagName === 'SELECT') return; if (e.key === 'd') toggleDetails(); });
}
export function toggleDetails(force) {
  const open = force != null ? force : !document.body.classList.contains('details');
  document.body.classList.toggle('details', open); try { localStorage.setItem('osviz.details', open ? '1' : ''); } catch (e) {}
  dispatchEvent(new Event('resize'));
}
try { if (localStorage.getItem('osviz.details') === '1' || /[?&]details\b/.test(location.search)) document.body.classList.add('details'); } catch (e) {}
