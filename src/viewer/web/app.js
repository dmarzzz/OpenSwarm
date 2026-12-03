// Feed + reducer + DOM. The server only forwards the event log; this file is the one place state is derived.
// the text page sets data-ui="text" and gets a stage that draws nothing; three.js is never fetched there
const TEXT = document.documentElement.dataset.ui === 'text';
const API = new URLSearchParams(location.search).get('api');
let v1Load = API ? import('./v1.js') : null;   // fetched alongside the stage, started once the state exists
const v1mod = () => v1Load || (v1Load = import('./v1.js'));   // the archive source needs its translator on either feed
const { Stage } = await import(TEXT ? './nostage.js' : './stage.js?v=ui1');
const HUD = await import('./hud.js?v=ui1');

const NONE = document.createElement('div');
const $ = (id) => document.getElementById(id) || NONE;
const ours = (m) => m && !/Receiving end does not exist|extension/i.test(String(m));
addEventListener('error', (e) => { if (ours(e.message)) $('run-sub').textContent = 'page error: ' + e.message; });
addEventListener('unhandledrejection', (e) => { const m = e.reason && e.reason.message || e.reason; if (ours(m)) $('run-sub').textContent = 'page error: ' + m; });
const stage = new Stage($('stage'), $('labels'));
const REDUCED = matchMedia('(prefers-reduced-motion: reduce)').matches;
const PHASES = ['build', 'deploy', 'spawn', 'boot', 'ready', 'open', 'play', 'close', 'seal'];

let S; reset();
const ANCHORS = new Set(['build.started', 'deploy.started', 'run.plan', 'run.created', 'host.info', 'host.spawned', 'vm.starting', 'vm.started', 'arena.open', 'arena.closed', 'run.sealed']);
let MODE = 'live', LIVE = [], lastLiveAt = 0, replayRun = null, replayEnded = false;
let ARCHIVE = null, archivePath = null, player = null, RUNS = [], SORT = { key: 'when', dir: -1 };
// the replay source (VW-2): local (this machine: the tap's roots or the provider behind --api) or archive (the archiver,
// reached through the tap's /archive/v1/* with the reader credential added there; the page never holds it). The choice
// sticks per browser; the tap says which archive URLs exist (/api/source) and is told the switch (POST /api/source).
let SOURCE = 'local', SRC = { source: 'local', url: null, urls: [], hasPassword: false, prefix: '/archive' }, LOCAL_RUNS = [], ARCHIVE_INDEX = null, archiveErr = null;
try { if (localStorage.getItem('osviz.source') === 'archive') SOURCE = 'archive'; } catch (e) {}
const ABASE = () => (SRC.prefix || '/archive') + '/v1/archive';
function reset() {
  S = { run: null, spec: null, host: null, image: null, hues: null, lines: 0, sealedAt: null, spunDown: false, agents: {}, order: [], hosts: {}, gateway: null, arena: { state: 'waiting', gameMs: 0, openT: null, closeReason: null },
    stats: null, counters: { acts: 0, calls: 0, usd: 0, priced: false, tokIn: 0, tokOut: 0, cached: 0, messages: 0, dispatched: 0, inflight: 0, edge: 0, probesOk: 0, probesFail: 0, hostProbesOk: 0, hostProbesFail: 0 }, open: new Set(), early: new Set(),
    replay: null, sealed: null, build: null, deploy: null, phase: { done: new Set(), live: null, fail: null }, tick: [] };
}
let spinTimer = null;
function spinDown() {  // the run is sealed: its VMs and services are gone, so the stage shows that
  if (!S.run || S.spunDown) return;
  S.spunDown = true;
  stage.spinDown(); schedule(); setTimeout(idlePortal, 1500);
}
// the arrival: a run lands on the waiting footprint. The lattice gives way, the camera comes in, the block rises.
// Live and replay both go through this, so testing a replay tests the live transition.
function arrive() { stage.arrive(); }
function hardReset() {
  closeCard(); clearTimeout(spinTimer);
  const keep = { build: S.build, deploy: S.deploy, host: S.host };
  reset(); S.build = keep.build; S.deploy = keep.deploy; S.host = keep.host; tickSeq = 0; $('tick-list').innerHTML = '';
  stage.sink(); stage.arenaState('waiting'); stage.view('waiting');
}
// one colour per agent: an analogous family around the run hue up to twelve agents; by side (policy or model) above
function agentHues(names, policies, hue) {
  const N = names.length;
  if (N <= 12) return names.map((_, i) => N === 1 ? hue : hue + (i / (N - 1) - 0.5) * 120);
  const sides = [...new Set(names.map((n) => (policies || {})[n] || 'agent'))];
  return names.map((n) => hue + (sides.indexOf((policies || {})[n] || 'agent') / Math.max(1, sides.length - 1) - 0.5) * 120);
}
// what the plate and the tiers say about the machine, from the records only: run.plan's sandbox (kind, runtime), the
// host profile (/v1/host when the provider gives one, else implied by the sandbox kind), and which feed the viewer reads
function hostDesc() {
  const h = S.host || {}; const sb = (S.plan && S.plan.sandbox) || {}; const kind = sb.kind || (S.spec || {}).sandbox || null;
  const profile = hostProfile.profile || (kind ? (kind === 'firecracker' ? 'native' : 'dev') : null);
  return { ...h, sandbox: kind, runtime: sb.runtime || null, cpus: sb.cpus, memoryMib: sb.memoryMib, profile, securityAccepted: hostProfile.securityAccepted ?? (profile === 'native'), feed: API ? 'provider' : 'tap', native: !!(S.run && S.run.native) };
}
let hostProfile = {};
function agent(n) { return S.agents[n] || (S.agents[n] = { name: n, state: 'absent', score: 0, rank: null, acts: 0, calls: 0, usd: 0, priced: false, bootMs: null, readyMs: null, startMs: null, probesOk: 0, probesFail: 0, ms: [], tokIn: 0, tokOut: 0, messages: 0, callList: [] }); }
const RANK = ['absent', 'starting', 'booted', 'ready', 'playing', 'done', 'failed'];
function advance(a, st, live) { if (st === 'done' || st === 'failed' || RANK.indexOf(st) > RANK.indexOf(a.state)) { a.state = st; if (live) stage.vm(a.name, st); } }
const VIEW = { build: 'waiting', deploy: 'rise', spawn: 'rise', boot: 'boot', ready: 'boot', open: 'open', play: 'open', close: 'open', seal: 'sealed' };
function phase(p, mode = 'live') { if (mode === 'live' && S.phase.live !== p && VIEW[p]) stage.view(VIEW[p]); phaseInner(p, mode); }
function phaseInner(p, mode = 'live') { if (mode === 'done') { S.phase.done.add(p); if (S.phase.live === p) S.phase.live = null; } else if (mode === 'fail') S.phase.fail = p; else { S.phase.live = p; for (const q of PHASES) if (PHASES.indexOf(q) < PHASES.indexOf(p) && (PHASES.indexOf(q) >= 2 || S.phase.live === q)) S.phase.done.add(q); } }

function apply(ev, live) {
  if (ev.agent && typeof ev.agent === 'string' && ev.agent.includes('/')) ev.agent = ev.agent.split('/').pop();  // one name everywhere
  const k = ev.kind, a = ev.agent ? agent(ev.agent) : null;
  switch (k) {
    case 'run.seen': if (S.run && S.run.name !== ev.run) hardReset(); S.runPath = ev.path || S.runPath; break;
    case 'run.created': if (S.run && S.run.name !== ev.run) hardReset();
      if (live) arrive();
      S.run = { name: ev.run, world: ev.world, seed: ev.seed, durationS: ev.durationS, agents: ev.agents, policies: ev.policies, t: ev.t, sandbox: null, client: null, recordFormat: ev.recordFormat };
      S.order = ev.agents.slice(); ev.agents.forEach(agent);
      setHue(ev.run); S.hues = agentHues(S.order, ev.policies, S.hue);
      stage.rise(); stage.service('orchestrator'); stage.service('record'); if (S.spec) stage.setProvider(S.spec.sandbox); stage.setAgents(S.order, S.hues); if (S.host) stage.setHost(hostDesc());
      phase('spawn'); break;
    case 'host.info': S.host = ev; stage.use(ev.host || ev.name); stage.setHost(hostDesc()); break;
    case 'image.resolved': S.image = ev; if (S.run) stage.setImage(ev); break;
    case 'run.spec': if (S.run) stage.setProvider(((ev.text.match(/\[sandbox\][^[]*kind\s*=\s*"([^"]+)"/) || [])[1])); S.spec = { sandbox: (ev.text.match(/\[sandbox\][^[]*kind\s*=\s*"([^"]+)"/) || [])[1], client: (ev.text.match(/client\s*=\s*"([^"]+)"/) || [])[1], model: (ev.text.match(/model\s*=\s*"([^"]+)"/) || [])[1] }; break;
    case 'host.spawned': S.hosts[ev.proc] = true; stage.service(ev.proc); break;
    case 'gateway.config': S.gateway = ev; for (const m of (ev.models && ev.models.length ? ev.models : [ev.mode])) stage.setModel(m); break;
    case 'vm.registered': if (ev.slot) a.slot = ev.slot; if (ev.model) a.model = ev.model; break;
    case 'run.plan': S.plan = ev; if (ev.image && S.run) stage.setImage(ev.image); if (S.run) stage.setHost(hostDesc()); break;
    case 'host.exited': S.hosts[ev.proc] = false; if (live) stage.serviceDown(ev.proc, ev.failed); break;
    case 'gateway.dispatch': S.counters.dispatched++; flight(S, S.counters, ev); if (live) stage.dispatch(ev.agent, ev.model); break;
    case 'vm.starting': advance(a, 'starting', live); phase('boot'); break;
    case 'vm.started': a.startMs = ev.ms; advance(a, 'starting', live); phase('boot'); break;
    case 'vm.stopping': case 'vm.stopped': if (a.state !== 'failed') advance(a, 'done', live); break;
    case 'vm.failed': advance(a, 'failed', live); break;
    case 'host.failed': phase('spawn', 'fail'); break;
    case 'run.native': if (S.run) S.run.native = true; break;
    case 'run.agents_confirmed': break;
    case 'vm.booted': a.bootMs = ev.ms; advance(a, 'booted', live); break;
    case 'vm.ready': a.readyMs = ev.ms; advance(a, 'ready', live); if (S.order.every((n) => RANK.indexOf(agent(n).state) >= 3)) phase('ready'); break;
    case 'vm.guest_ready': case 'vm.fact_ready': advance(a, 'ready', live); break;
    case 'agent.started': if (a.state === 'ready') advance(a, 'playing', live); break;
    case 'agent.exited': a.episode = { n: ev.n, exit: ev.exitCode ?? null, signal: ev.signal ?? null, episodes: ev.episodes ?? null, durationMs: ev.durationMs ?? ev.ms ?? null, peakMemBytes: ev.peakMemBytes ?? null, peakMemKey: ev.peakMemKey || null, cpuUs: ev.cpuUs ?? null, oomKills: ev.oomKills ?? null, why: ev.why || null }; break;
    case 'vm.probe': if (ev.ok) { a.probesOk++; S.counters.probesOk++; } else { a.probesFail++; S.counters.probesFail++; } stage.probe(ev.agent, !!ev.ok); break;
    case 'host.probe': if (ev.ok) S.counters.hostProbesOk++; else S.counters.hostProbesFail++; stage.hostProbe(!!ev.ok); break;
    case 'vm.done': advance(a, 'done', live); break;
    case 'vm.survivors': if (ev.n > 0 && a.state !== 'failed') { a.survivors = ev.n; } break;
    case 'arena.open_input': S.arena.openT = ev.t; break;
    case 'arena.open': S.arena.state = 'open'; S.arena.openT = S.arena.openT || ev.t; S.arena.rules = ev; if (live) stage.arenaState('open'); phase('open'); break;
    case 'agent.act': if (live) a.lastAct = performance.now(); a.acts++; S.counters.acts++; if (a.state === 'ready') advance(a, 'playing', live); if (live) stage.act(ev.agent); if (S.phase.live !== 'play' && S.arena.state === 'open') phase('play'); break;
    case 'agent.score': a.score = ev.value; a.rank = ev.rank; if (live) stage.setScore(ev.agent, ev.value); break;
    case 'arena.post': if (ev.type === 'round' && ev.data) { const d = ev.data; S.arena.round = d.round ?? d.n ?? S.arena.round;
        const r = S.arena.rules; if (r && r.durationS && r.params && r.params.roundS) S.arena.rounds = Math.round(r.durationS / r.params.roundS);
        S.arena.roundStats = Object.entries(d).filter(([k, v]) => typeof v === 'number' && k !== 'round' && k !== 'n').slice(0, 3); }
      if (live && (ev.type === 'standings' || ev.type === 'round')) stage.wave(); break;
    case 'agent.message': a.messages = (a.messages || 0) + 1; S.counters.messages++; if (live) stage.message(ev.agent, ev.to, ev.chars); break;
    case 'arena.stats': S.stats = ev; S.arena.gameMs = ev.gameMs; if (ev.state === 'closed' && S.arena.state !== 'closed') { S.arena.state = 'closed'; } break;
    case 'edge.request': S.counters.edge++; if (live) stage.edgeHit(ev.agent); break;
    case 'gateway.call': { const p = priced(ev.usd); S.counters.calls++; S.counters.tokIn += ev.tokensIn || 0; S.counters.tokOut += ev.tokensOut || 0; S.counters.cached += ev.cached || 0;
      if (p) { S.counters.usd += ev.usd; S.counters.priced = true; } flight(S, S.counters, ev);
      if (a) { a.calls++; if (p) { a.usd += ev.usd; a.priced = true; } a.tokIn += ev.tokensIn || 0; a.tokOut += ev.tokensOut || 0; if (ev.ms != null) { a.ms.push({ ms: ev.ms, ok: ev.status === 200 }); if (a.ms.length > 48) a.ms.shift(); } a.callList.push({ call: ev.call ?? null, model: ev.model, status: ev.status, tokIn: ev.tokensIn || 0, tokOut: ev.tokensOut || 0, usd: p ? ev.usd : null, ms: ev.ms, t: ev.t }); if (a.callList.length > 200) a.callList.shift(); } if (live) stage.call(ev.agent, ev.status === 200, ev.model); break; }
    case 'arena.closed': S.arena.state = 'closed'; S.arena.closeReason = ev.closeReason; S.arena.final = ev; if (live) { stage.arenaState('closed'); stage.closed(); }
      for (const [n, s] of Object.entries(ev.scores || {})) { agent(n).score = s / (ev.scale || 1); agent(n).rank = (ev.ranks || {})[n]; if (live) stage.setScore(n, agent(n).score); } phase('close'); break;
    case 'replay.verdict': S.replay = ev; if (live) stage.witnessLit(!!ev.match, ev.by || null); break;
    case 'run.sealed': S.sealed = ev; S.sealedAt = (ev.t && ev.t <= (ev.rx || Date.now())) ? ev.t : (ev.rx || Date.now()); phase('seal', 'live'); phase('seal', 'done'); if (!ev.ok) phase(ev.phase || 'seal', 'fail'); stage.seal(!!ev.ok);
      // live: 20 s after the record's seal time; paced replay: 20 s of player time; an archived run opened at its end: never (it stands sealed)
      clearTimeout(spinTimer); if (live) spinTimer = setTimeout(spinDown, MODE === 'live' ? Math.max(0, SPIN_MS - (Date.now() - S.sealedAt)) : SPIN_MS / ((player && player.speed) || +$('replay-speed').value || 4)); break;
    case 'build.started': S.build = { name: ev.name, steps: [], n: 0, ok: null, t: ev.t }; phase('build'); break;
    case 'build.step': if (!S.build) S.build = { name: ev.name, steps: [], n: 0, ok: null }; S.build.n = ev.n; S.build.steps.push({ text: ev.crate + (ev.fresh ? ' (fresh)' : '') }); break;
    case 'build.message': if (S.build) S.build.steps.push({ text: ev.text, cls: ev.level === 'error' ? 'err' : 'warn' }); break;
    case 'build.finished': if (!S.build) S.build = { name: ev.name, steps: [], n: 0 }; S.build.ok = ev.ok; phase('build', ev.ok ? 'done' : 'fail'); break;
    case 'deploy.started': S.deploy = { host: ev.host, name: ev.name, steps: [], ok: null }; phase('deploy'); break;
    case 'deploy.step': if (!S.deploy) S.deploy = { steps: [], ok: null }; S.deploy.steps.push({ text: ev.line || ev.text || '' }); break;
    case 'deploy.finished': if (!S.deploy) S.deploy = { steps: [] }; S.deploy.ok = ev.ok; phase('deploy', ev.ok ? 'done' : 'fail'); if (ev.ok && S.host) { stage.setHost(hostDesc()); stage.rise(); } break;
    case 'ghost.started': S.ghost = { source: ev.source, speed: ev.speed }; break;
    case 'ghost.finished': S.ghost = null; break;
    default: break;
  }
  if (/^(agent\.|arena\.|edge\.|gateway\.call|vm\.)/.test(k) && k !== 'arena.closed') { S.lines++; if (live && (S.lines < 50 || S.lines % 5 === 0)) stage.recordLines(S.lines); }
  if (TICK[k] !== undefined) pushTick(ev);
}

// a gateway row prices a call only with a number: `"usd": null` (or no field) is unpriced, never $0
const priced = (usd) => typeof usd === 'number' && Number.isFinite(usd);
// one model call across its dispatch and its settlement: the gateway's call number, else the request id
const callKey = (ev) => ev.call ?? ev.request ?? null;
// in flight: dispatched and not settled, as a count in C.inflight. A settlement can arrive before its dispatch (a spend
// row's time is the call's start, and a time-ordered feed delivers it first). The tap marks its events for that: a
// dispatch whose settlement came first has `late`, a settlement that ended an open dispatch has `closes` (EVENTS.md).
// A feed without the marks (the v1 translator, an archived run, which may also be re-sorted by time) matches keys
// here in X.open / X.early, which then hold only that feed's keys.
function flight(X, C, ev) {
  const disp = ev.kind === 'gateway.dispatch', key = callKey(ev);
  if (disp && 'late' in ev) { if (!ev.late) C.inflight++; return; }
  if (!disp && 'closes' in ev) { if (ev.closes) C.inflight = Math.max(0, C.inflight - 1); return; }
  if (key == null) return;
  if (disp) { if (X.early.has(key)) X.early.delete(key); else X.open.add(key); }
  else if (X.open.has(key)) X.open.delete(key); else X.early.add(key);
  C.inflight = X.open.size;
}
const money = (v, isPriced, digits = 4) => isPriced ? '$' + v.toFixed(digits) : 'unpriced';

// ---- the live run's totals. The tap keeps running counters per run, independent of its capped event log, and sends
// them with each snapshot as of the snapshot's seq; every live event after it is added here (by the same rules as
// `apply`), whatever the page is showing. rebuildLive takes its counters from these, so a page that connects late,
// reconnects or comes back from a replay shows the record's totals, not a count of whatever the buffers still hold.
// `exact`: the totals start at the run's beginning (the tap's snapshot, or the run's first event, run.seen, seen here).
let TOTALS = {};
function newTotals(exact) { return { exact, acts: 0, calls: 0, usd: 0, priced: false, tokIn: 0, tokOut: 0, cached: 0, messages: 0, dispatched: 0, edge: 0, probesOk: 0, probesFail: 0, hostProbesOk: 0, hostProbesFail: 0, lines: 0, inflight: 0, open: new Set(), early: new Set(), agents: {} }; }
function tally(T, ev) {
  const k = ev.kind, n = typeof ev.agent === 'string' && ev.agent ? ev.agent.split('/').pop() : null;
  const a = n ? (T.agents[n] || (T.agents[n] = { acts: 0, calls: 0, usd: 0, priced: false, tokIn: 0, tokOut: 0, messages: 0 })) : null;
  if (k === 'agent.act') { T.acts++; if (a) a.acts++; }
  else if (k === 'gateway.call') { const p = priced(ev.usd); T.calls++; T.tokIn += ev.tokensIn || 0; T.tokOut += ev.tokensOut || 0; T.cached += ev.cached || 0; if (p) { T.usd += ev.usd; T.priced = true; } flight(T, T, ev);
    if (a) { a.calls++; a.tokIn += ev.tokensIn || 0; a.tokOut += ev.tokensOut || 0; if (p) { a.usd += ev.usd; a.priced = true; } } }
  else if (k === 'gateway.dispatch') { T.dispatched++; flight(T, T, ev); }
  else if (k === 'agent.message') { T.messages++; if (a) a.messages++; }
  else if (k === 'edge.request') T.edge++;
  else if (k === 'vm.probe') { if (ev.ok) T.probesOk++; else T.probesFail++; }
  else if (k === 'host.probe') { if (ev.ok) T.hostProbesOk++; else T.hostProbesFail++; }
  if (/^(agent\.|arena\.|edge\.|gateway\.call|vm\.)/.test(k) && k !== 'arena.closed') T.lines++;
}
function fromServer(t) { const T = { ...newTotals(true), ...t, open: new Set(), early: new Set(), agents: {} }; for (const [n, a] of Object.entries(t.agents || {})) T.agents[n] = { ...a }; return T; }
// after a rebuild from the buffer: the counters the panels show come from the run's totals, when they are whole
function adoptTotals() {
  const T = S.run && TOTALS[S.run.name]; if (!T || !T.exact) return;
  for (const f of ['acts', 'calls', 'usd', 'priced', 'tokIn', 'tokOut', 'cached', 'messages', 'dispatched', 'edge', 'probesOk', 'probesFail', 'hostProbesOk', 'hostProbesFail']) S.counters[f] = T[f];
  S.open = new Set(T.open); S.early = new Set(T.early); S.counters.inflight = T.inflight; S.lines = T.lines;
  for (const n of Object.keys(S.agents)) if (!T.agents[n]) Object.assign(S.agents[n], { acts: 0, calls: 0, usd: 0, priced: false, tokIn: 0, tokOut: 0, messages: 0 });
  for (const [n, t] of Object.entries(T.agents)) { const a = agent(n); a.acts = t.acts; a.calls = t.calls; a.usd = t.usd; a.priced = t.priced; a.tokIn = t.tokIn; a.tokOut = t.tokOut; a.messages = t.messages; }
}

// ---- hue: one hue per run name (the spec name, before the timestamp), skipping the red and amber bands
function setHue(name) {
  const base = (name || '').replace(/-\d{8}t\d{6}z.*$/i, '');
  let h = 2166136261; for (const c of base) { h ^= c.charCodeAt(0); h = Math.imul(h, 16777619) >>> 0; }
  const hue = 95 + (h % 225); S.hue = hue;
  document.documentElement.style.setProperty('--hue', hue); stage.setHue(hue); drawHud(hue);
}

// ---- ticker
const TICK = {
  'run.created': (e) => [`${e.world ? e.world + ' · ' : ''}seed ${e.seed} · ${e.agents.length} agents · ${e.durationS}s`, 'hot'],
  'host.spawned': (e) => [`${e.proc} up`],
  'gateway.config': (e) => [[e.gatewayMode || (e.mode !== 'live' && e.mode !== 'replay' && e.mode !== 'archive' ? e.mode : null), (e.models || []).join(', '), e.totalUsd != null ? '$' + e.totalUsd + ' cap' : null].filter(Boolean).join(' · ')],
  'host.info': (e) => [`machine ${e.name} · ${e.ip}`, 'hot'],
  'image.resolved': (e) => [`image ${e.reference} · ${(e.digest || '').replace('sha256:', '').slice(0, 12)}${e.late ? ' (from the seal)' : ''}`, 'hot'],
  'vm.started': (e) => [e.ms != null ? `${e.agent} vm started ${e.ms} ms` : `${e.agent} vm running`],
  'vm.starting': (e) => [`${e.agent} vm starting`],
  'gateway.dispatch': (e) => [`${e.agent} -> ${e.model} dispatched${e.usdReserved != null ? ' · $' + Number(e.usdReserved).toFixed(4) + ' reserved' : ''}`],
  'host.exited': (e) => [`${e.proc} ${e.failed ? 'FAILED' : 'exited'}${e.code != null ? ' ' + e.code : ''}`, e.failed ? 'bad' : ''],
  'run.plan': (e) => [`plan · ${(e.agents || []).length} agents · ${(e.sandbox || {}).kind || ''} · ${(e.image || {}).reference || ''}`, 'hot'],
  'vm.stopped': (e) => [`${e.agent} vm stopped`],
  'vm.failed': (e) => [`${e.agent} vm FAILED: ${e.why || ''}`, 'bad'],
  'agent.episode': (e) => [`${e.agent} episode ${e.n} ${e.state}${e.exitCode != null ? ' exit ' + e.exitCode : ''} · ${e.ms} ms · ${Math.round((e.peakMemBytes || 0) / 1048576)} MiB`],
  'host.failed': (e) => [`${e.proc} failed: ${e.why}`, 'bad'],
  'vm.booted': (e) => [`${e.agent} booted ${e.ms} ms`],
  'vm.ready': (e) => [`${e.agent} ready${e.ms != null ? ` ${e.ms} ms` : ''}`, 'hot'],
  'vm.probe': (e) => e.ok ? undefined : [`${e.agent} probe ${e.name} FAILED: ${e.detail}`, 'bad'],
  'host.probe': (e) => [`host probe ${e.name} ${e.ok ? 'ok' : 'FAILED'}`, e.ok ? '' : 'bad'],
  'agent.started': (e) => [`${e.agent} runner start`],
  'agent.exited': (e) => [`${e.agent} runner exit ${e.ms} ms`],
  'arena.open': (e) => [`${e.move} · ${e.task} · ${e.agents} agents · ${e.durationS}s`, 'hot'],
  'agent.act': (e) => [`${e.agent} ${short(e.body)}`],
  'arena.post': (e) => [`${e.type}: ${e.move || ''}`],
  'agent.message': (e) => { const to = Array.isArray(e.to) ? e.to : (e.to ? [String(e.to)] : []); return [`${e.agent} says to ${to.length === (S.order.length - 1) || to[0] === 'public' || to[0] === 'all' ? 'all' : to.join(', ')}: ${e.preview || ''}`, 'hot']; },
  'gateway.call': (e) => !e.agent ? [`gateway self-check ${e.route || ''} · ${e.status}${e.basis === 'refused' ? ' · refused as expected' : ''}`] : [`${e.agent.replace(/^[^/]*\//, '')} -> ${e.model || e.route} ${e.status} · ${e.tokensIn}in ${e.tokensOut}out · ${money(e.usd, priced(e.usd))} · ${e.ms} ms`, e.status === 200 ? '' : 'bad'],
  'vm.done': (e) => [`${e.agent} done: ${e.why}`],
  'vm.survivors': (e) => e.n ? [`${e.agent} survivors ${e.n}`, 'bad'] : undefined,
  'arena.closed': (e) => [`closed: ${e.closeReason}`, 'hot'],
  'replay.verdict': (e) => [e.match ? `replay match${e.events != null ? ' · ' + e.events + ' events' : ''}${e.by ? ' · by ' + e.by : ''}` : `replay MISMATCH ${e.error || ''}`, e.match ? 'hot' : 'bad'],
  'run.sealed': (e) => [`sealed · ${e.ok ? 'ok' : 'failed: ' + e.why}${e.wallMs ? ' · ' + (e.wallMs / 1000).toFixed(1) + 's wall' : ''}`, e.ok ? 'hot' : 'bad'],
  'build.started': (e) => [`build ${e.name}`, 'hot'], 'build.step': (e) => [`${e.crate}`], 'build.message': (e) => [e.text, e.level === 'error' ? 'bad' : ''],
  'build.finished': (e) => [`build ${e.ok ? 'ok' : 'FAILED'} · ${e.steps} crates`, e.ok ? 'hot' : 'bad'],
  'deploy.started': (e) => [`deploy ${e.name || ''} -> ${e.host || ''}`, 'hot'], 'deploy.step': (e) => [e.line || e.text || ''],
  'deploy.finished': (e) => [`deploy ${e.ok ? 'ok' : 'FAILED'}`, e.ok ? 'hot' : 'bad'],
  'note': (e) => [e.line || e.text || JSON.stringify(e)],
  'ghost.started': (e) => [`replaying ${e.source} at ${e.speed}x`, 'hot'], 'ghost.finished': (e) => [`replay of ${e.source} ${e.ok ? 'done' : 'stopped'}`],
};
function short(b) { if (!b) return ''; const s = JSON.stringify(b); return s.length > 60 ? s.slice(0, 57) + '...' : s; }
function pushTick(ev) { const r = TICK[ev.kind](ev); if (!r) return;
  // a burst of the same line for many agents (200 VMs stopping) is one row with a count, not 200 rows
  const what = String(r[0]).replace(/^\S*agent-\d+\S*\s*/, ''), last = S.tick[S.tick.length - 1];
  if (last && last.k === ev.kind && last.what === what && what && (ev.agent || /agent-\d+/.test(r[0]))) {
    last.n = (last.n || 1) + 1; last.s = `${last.n} agents · ${what}`; last.seq = ev.seq; last.t = ev.t || ev.rx; last.agent = ''; last.dirty = true; return; }
  S.tick.push({ seq: ev.seq, t: ev.t || ev.rx, k: ev.kind, s: r[0], what, cls: r[1] || '', agent: ev.agent || '' }); if (S.tick.length > TICK_CAP) S.tick.shift(); }
const TICK_CAP = TEXT ? 600 : 60;
const SPIN_MS = TEXT ? 0 : 20000;   // how long a sealed run stands before the stage spins it down (the text page has no spin-down)
function hms(ms) { const d = new Date(ms); return d.toISOString().slice(11, 23); }
function mmss(ms) { const s = Math.max(0, Math.floor(ms / 1000)); return `${String(Math.floor(s / 60)).padStart(2, '0')}:${String(s % 60).padStart(2, '0')}`; }

// ---- DOM
let dirty = false;
function render() { dirty = false;
  const r = S.run, sp = S.spec || {};
  document.body.classList.toggle('idle', MODE === 'live' && (!r || S.spunDown));
  document.body.classList.toggle('replay', MODE === 'replay'); document.body.classList.toggle('spun-down', !!S.spunDown); document.body.classList.toggle('card-open', !!cardHit);
  const md = $('mode'); md.className = 'label ' + MODE;
  document.body.classList.toggle('archive', MODE === 'replay' && !replayRun); $('prev-runs').classList.toggle('hidden', !(MODE === 'replay' && replayRun));
  let headSub = null;
  if (MODE === 'replay') { $('mode-text').textContent = replayRun ? 'replay' : 'archive'; $('mode-host').textContent = replayRun || loadingRun || ''; $('mode-note').textContent = loadingRun ? 'loading' : player ? `${player.speed}x` : replayRun ? 'sealed' : 'pick a run'; }
  else {
    // two facts, said plainly: is the viewer connected to a host, and is anything on air
    const connected = externalConnected != null ? externalConnected : (es && es.readyState === 1 && gotSnapshot);
    const age = lastLiveAt ? (Date.now() - lastLiveAt) / 1000 : Infinity; const rec = connected && age < 6 && !S.sealed;
    md.classList.toggle('receiving', rec); md.classList.toggle('offline', !connected); md.classList.toggle('connected', connected && !rec); stage.setConnected(connected);
    const ago = (s) => s < 90 ? Math.round(s) + ' s ago' : s < 5400 ? Math.round(s / 60) + ' min ago' : Math.round(s / 3600) + ' h ago';
    const host = (S.host && S.host.name) || 'host';
    let state, note = '';
    if (!connected) { state = 'disconnected'; note = 'no host feed'; }
    else if (rec) { state = 'on air'; note = S.arena.state === 'open' ? 'playing' : S.run ? 'starting up' : ''; }
    else if (S.sealed && !S.spunDown) { state = 'connected'; note = 'sealed · spinning down'; }   // the 3D page's 20 s of spin-down; the text page goes idle at once
    else if (S.sealed) { state = 'connected'; note = 'idle'; headSub = `nothing running · <a href="#" id="last-run-link">last run</a> sealed ${ago((Date.now() - S.sealedAt) / 1000)}`; }
    else if (r) { state = 'connected'; note = `run in progress · quiet ${ago(age).replace(' ago', '')}`; }
    else { state = 'connected'; note = 'idle'; headSub = 'nothing running'; }
    $('mode-text').textContent = state; $('mode-host').textContent = host; $('mode-note').textContent = note; }
  $('head-label').textContent = r ? ['openswarm', sp.sandbox, sp.client && (sp.client + (sp.model ? ' ' + sp.model : ''))].filter(Boolean).join(' // ') : 'openswarm // waiting for a run';
  const idle = MODE === 'live' && (!r || S.spunDown);
  $('run-name').textContent = idle ? 'waiting for a run' : r ? r.name : (S.build ? S.build.name : MODE === 'replay' ? 'archive' : 'waiting for a run');
  if (idle && headSub) { $('run-sub').innerHTML = headSub; const lk = $('last-run-link'); if (lk) lk.onclick = async (e) => { e.preventDefault(); if (!RUNS.length) await loadRuns(); const p = (RUNS.find((x) => x.name === S.run.name) || {}).path; if (p) selectRun(p); }; }
  else $('run-sub').textContent = r && !idle ? `${r.world ? r.world + ' · ' : ''}seed ${r.seed} · ${r.agents.length} agents · ${r.durationS}s · ${S.arena.state}${S.arena.closeReason ? ': ' + S.arena.closeReason : ''}` : '';
  renderWorld(); if (cardHit && cardHit.agent && !$('card').classList.contains('hidden')) fillCard(cardHit);
  for (const li of $('phases').children) { const p = li.dataset.p; li.className = S.phase.fail === p ? 'fail' : S.phase.live === p ? 'live' : S.phase.done.has(p) ? 'done' : ''; }
  const b = S.build || S.deploy; $('build').classList.toggle('hidden', !b || (S.run && S.run.t > (b.t || 0) + 1));
  if (b) { const isB = S.build && (!S.deploy || S.phase.live === 'build'); const x = isB ? S.build : S.deploy;
    $('build-label').textContent = isB ? 'build' : 'deploy'; $('build-name').textContent = x.name || x.host || '·';
    $('build-sub').textContent = x.ok === null || x.ok === undefined ? (isB ? `${x.n || 0} crates so far` : 'running') : x.ok ? 'ok' : 'failed';
    $('build-steps').innerHTML = x.steps.slice(-6).map((s) => `<li class="${s.cls || ''}">${esc(s.text)}</li>`).join(''); }
  const gameMs = S.arena.state === 'open' && S.arena.openT && !S.stats ? Date.now() - S.arena.openT : S.arena.gameMs;
  $('ro-clock').textContent = mmss(gameMs || 0);
  const ready = S.order.filter((n) => RANK.indexOf(agent(n).state) >= 3 && agent(n).state !== 'failed').length;
  $('ro-ready').innerHTML = `${ready}<span class="of">/${S.order.length}</span>`;
  $('ro-acts').textContent = S.counters.acts; $('ro-acts-rate').textContent = S.stats ? `${(S.stats.actionsPerS || 0).toFixed(2)}/s · ${S.stats.requestsPerS?.toFixed(1) || 0} req/s` : '';
  $('ro-calls').textContent = S.counters.calls; $('ro-tokens').textContent = S.counters.calls ? `${kfmt(S.counters.tokIn)} in · ${kfmt(S.counters.tokOut)} out` : '';
  $('ro-usd').textContent = S.counters.priced ? '$' + S.counters.usd.toFixed(4) : S.counters.calls ? 'unpriced' : '·';
  $('ro-p95').textContent = S.stats && S.stats.actP95Ms ? `${S.stats.actP95Ms.toFixed(0)} ms` : '·'; $('ro-edge').textContent = S.counters.edge ? `${S.counters.edge} edge req` : '';
  const pf = S.counters.probesFail + S.counters.hostProbesFail; $('ro-probes').textContent = S.counters.probesOk + S.counters.hostProbesOk + pf; $('ro-probes-sub').textContent = pf ? `${pf} failed` : (S.counters.probesOk ? 'all ok' : '');
  const rp = $('ro-replay'); rp.textContent = S.replay ? (S.replay.match ? 'match' : 'mismatch') : (S.sealed ? '·' : '…'); rp.className = S.replay ? (S.replay.match ? 'ok' : 'bad') : '';
  $('agent-table').querySelector('tbody').innerHTML = S.order.map((n) => { const a = agent(n); return `<tr><td class="n"><span class="dot ${a.state}"></span>${n}</td><td class="r score">${a.score ? fmtScore(a.score) : ''}</td><td class="r">${a.acts ? a.acts + ' act' : (a.readyMs ? a.readyMs + ' ms' : a.state)}</td><td class="r">${a.calls ? a.calls + (a.priced ? ' · $' + a.usd.toFixed(3) : '') : ''}</td></tr>`; }).join('');
  renderTicker();
  const go = $('replay-go'); go.innerHTML = (player && !player.paused ? 'pause' : (player && player.paused ? 'resume' : 'play')) + '<kbd>p</kbd>'; go.classList.toggle('live', !!player && !player.paused);
  $('speed-btn').textContent = ($('replay-speed').value || '4') + '×';
  renderUi();
  if (window.__onRender) window.__onRender(); for (const fn of window.__renderHooks || []) fn();
}
// UI-0001: the four places and the stage read one context; the stage eases toward it every frame
function uiCtx() {
  const connected = externalConnected != null ? externalConnected : (es && es.readyState === 1 && gotSnapshot);
  const span = MODE === 'replay' ? archiveSpan() : null;
  const gameMs = S.arena.state === 'open' && S.arena.openT && !S.stats ? Date.now() - S.arena.openT : S.arena.gameMs;
  const spinLeft = MODE === 'live' && S.sealed && !S.spunDown && !TEXT ? Math.max(0, SPIN_MS - (Date.now() - S.sealedAt)) : null;
  return { S, mode: MODE, connected: !!connected, replayRun, player, speed: +$('replay-speed').value || 4, source: SOURCE, runs: SOURCE === 'local' ? LOCAL_RUNS : RUNS, archive: ARCHIVE, live: LIVE,
    loading: loadingRun ? (loadingRow || { name: loadingRun }) : null, span, pos: playerPos(), lastLiveAt, gameMs, spinLeft, focus: FOCUS, archiveBase: (SRC.url || '').replace(/\/$/, '') + '/v1/archive', api: UI_API };
}
const UI_API = {
  replay: () => replay(),
  speed: () => $('speed-btn').click(),
  selectRun: (p) => selectRun(p),
  replayLast: async () => { if (!LOCAL_RUNS.length) await loadRuns(); const name = S.run && S.run.name; const r = LOCAL_RUNS.find((x) => x.name === name) || LOCAL_RUNS[0]; if (r) { if (SOURCE !== 'local') setSource('local'); selectRun(r.path); } },
  focusAgent: (n) => openCard({ agent: n }),
  unfollow: () => closeCard(),
  seekTime: (t) => { const sp = archiveSpan(); if (sp && sp.end > sp.start) seekTo((t - sp.start) / (sp.end - sp.start)); },
  seekEnd: () => seekTo(1),
};
let lastCtx = null;
function renderUi() { const c = uiCtx(); HUD.renderHud(c); lastCtx = c; if (stage.setCtx) stage.setCtx(c); }
let tickSeq = 0, FOCUS = null;
function setFocus(name) { FOCUS = name || null; for (const li of $('tick-list').children) li.classList.toggle('off', !!FOCUS && li.dataset.agent !== FOCUS); stage.setFocusAgent(FOCUS); }
function renderTicker() {  // append only: a row animates once, when it arrives
  const list = $('tick-list');
  if (!S.tick.length || S.tick[0].seq > tickSeq + 1000000) { list.innerHTML = ''; tickSeq = 0; }
  for (const t of S.tick) if (t.dirty && t.li) { t.li.querySelector('.s').textContent = t.s; t.li.querySelector('.t').textContent = hms(t.t); t.dirty = false; }
  for (const t of S.tick) if (t.seq > tickSeq && !t.li) { const li = document.createElement('li'); t.li = li; t.dirty = false; li.className = t.cls; li.dataset.seq = t.seq;
    li.dataset.agent = t.agent; if (FOCUS && t.agent !== FOCUS) li.classList.add('off');
    li.innerHTML = `<span class="t">${hms(t.t)}</span><span class="k">${t.k}</span><span class="s">${esc(t.s)}</span>`; list.appendChild(li); tickSeq = Math.max(tickSeq, t.seq); }
  while (list.children.length > TICK_CAP) list.removeChild(list.firstChild);
  if (!FOCUS) list.scrollTop = list.scrollHeight;   // the log follows inside its own box; the page never jumps
}
// ---- world state: what the world reports (arena.stats fields, scores) under one tab at the bottom
function renderWorld() {
  const st = S.stats, skip = new Set(['v', 'seq', 't', 'rx', 'kind', 'run', 'mode', 'state', 'gameMs']);
  const num = (v) => typeof v === 'number' ? (Number.isInteger(v) ? v.toLocaleString() : v < 10 ? v.toFixed(2) : Math.round(v).toLocaleString()) : String(v);
  const rows = [['state', S.arena.state], ['clock', mmss(S.arena.gameMs || 0)]];
  if (st) for (const [k, v] of Object.entries(st)) if (!skip.has(k) && (typeof v === 'number' || typeof v === 'string')) rows.push([k.replace(/([A-Z])/g, ' $1').replace(/ Ms$/, ' ms').replace(/ Per S$/, '/s').toLowerCase(), num(v)]);
  $('world-stats').innerHTML = rows.map((r) => `<dt>${esc(r[0])}</dt><dd>${esc(r[1])}</dd>`).join('');
  $('world-line').textContent = `${S.arena.state} · ${mmss(S.arena.gameMs || 0)}${st ? ` · ${(st.actionsPerS || 0).toFixed(1)} act/s · ${(st.requestsPerS || 0).toFixed(1)} req/s` : ''}${S.counters.acts ? ` · ${S.counters.acts} acts` : ''}`;
  const scored = S.order.map(agent).filter((a) => a.score).sort((x, y) => y.score - x.score); const top = scored[0] ? scored[0].score : 0;
  $('world-scores').innerHTML = scored.slice(0, 10).map((a) => `<span class="n">${esc(a.name)}</span><span class="bt"><i style="width:${top > 0 ? Math.max(0, a.score / top * 100) : 0}%"></i></span><span class="v">${fmtScore(a.score)}${a.rank ? ' · #' + a.rank : ''}</span>`).join('');
}
function esc(s) { return String(s).replace(/[&<>]/g, (c) => ({ '&': '&amp;', '<': '&lt;', '>': '&gt;' }[c])); }
function kfmt(n) { return n >= 1e6 ? (n / 1e6).toFixed(2) + 'M' : n >= 1e3 ? (n / 1e3).toFixed(1) + 'k' : String(n); }
function fmtScore(n) { return Math.abs(n) >= 1000 ? Math.round(n).toLocaleString() : String(Math.round(n * 10) / 10); }
function schedule() { if (!dirty) { dirty = true; requestAnimationFrame(render); } }
setInterval(() => { schedule(); }, 1000);

// ---- HUD frame (corner brackets, hairlines split by a diamond, ticks)
function drawHud(hue) {
  const w = innerWidth, h = innerHeight, u = Math.min(w, h), m = u * 0.008, arm = u * 0.065, gap = u * 0.025, dia = u * 0.005, ts = u * 0.005, tl = u * 0.009;
  const c = `hsl(${hue} 90% 55%)`; let s = '';
  const L = (x1, y1, x2, y2, a, sw) => `<line x1="${x1}" y1="${y1}" x2="${x2}" y2="${y2}" stroke="${c}" stroke-opacity="${a}" stroke-width="${sw}"/>`;
  const cw = u * 0.002, fw = Math.max(0.6, u * 0.0006);
  for (const [x, y, sx, sy] of [[m, m, 1, 1], [w - m, m, -1, 1], [m, h - m, 1, -1], [w - m, h - m, -1, -1]]) { s += L(x, y, x + sx * arm, y, 0.5, cw) + L(x, y, x, y + sy * arm, 0.5, cw); }
  for (const [x1, y1, x2, y2, cx, cy] of [[m + arm, m, w - m - arm, m, w / 2, m], [m + arm, h - m, w - m - arm, h - m, w / 2, h - m], [m, m + arm, m, h - m - arm, m, h / 2], [w - m, m + arm, w - m, h - m - arm, w - m, h / 2]]) {
    const horiz = y1 === y2;
    s += horiz ? L(x1, y1, cx - gap, y1, 0.15, fw) + L(cx + gap, y1, x2, y2, 0.15, fw) : L(x1, y1, x1, cy - gap, 0.15, fw) + L(x1, cy + gap, x2, y2, 0.15, fw);
    s += `<path d="M${cx} ${cy - dia}L${cx + dia} ${cy}L${cx} ${cy + dia}L${cx - dia} ${cy}Z" fill="${c}" fill-opacity="0.35"/>`;
    for (let i = 1; i < 20; i++) { const f = i / 20, len = i % 5 === 0 ? tl : ts; if (horiz) { const x = x1 + (x2 - x1) * f; if (Math.abs(x - cx) < gap) continue; s += L(x, y1, x, y1 + (y1 < h / 2 ? len : -len), 0.12, fw); } else { const y = y1 + (y2 - y1) * f; if (Math.abs(y - cy) < gap) continue; s += L(x1, y, x1 + (x1 < w / 2 ? len : -len), y, 0.12, fw); } }
  }
  const svg = $('hud'); if (svg.tagName !== 'svg') return; svg.setAttribute('viewBox', `0 0 ${w} ${h}`); svg.innerHTML = s;
}
addEventListener('resize', () => drawHud(+getComputedStyle(document.documentElement).getPropertyValue('--hue')));
drawHud(196);

// ---- feed
let es = null, gotSnapshot = false, watchdog = null, externalConnected = null;
function connect() {
  if (es) return;
  es = new EventSource('/api/events'); gotSnapshot = false;
  // the watchdog: 4 s to open, then 30 s for the snapshot (a long run's snapshot is megabytes)
  const arm = (ms) => { clearTimeout(watchdog); watchdog = setTimeout(() => { if (!gotSnapshot && es) { es.close(); es = null; $('run-sub').textContent = 'feed stalled, reconnecting'; connect(); } }, ms); };
  arm(20000); es.onopen = () => arm(60000);   // a busy run's first snapshot is tens of thousands of events: give it time
  es.onmessage = (m) => {
    const ev = JSON.parse(m.data);
    if (ev.kind === 'gap') { es.close(); es = null; $('run-sub').textContent = 'feed fell behind, resyncing'; connect(); return; }   // events were lost: a fresh snapshot
    if (ev.kind === 'snapshot') {
      gotSnapshot = true; clearTimeout(watchdog);
      TOTALS = {}; if (ev.run && ev.totals) TOTALS[ev.run] = fromServer(ev.totals);   // the totals as of the snapshot's seq
      LIVE = ev.events.filter((e) => e.mode === 'live' || !e.mode); lastLiveAt = LIVE.length ? LIVE[LIVE.length - 1].rx : 0;
      const ctl = ev.events.filter((e) => e.mode === 'control'); const last = ctl[ctl.length - 1];
      if (MODE === 'live') rebuildLive(); return;   // in a replay the buffer refreshes quietly; leaving the replay rebuilds from it
    }
    route(ev); schedule();
  };
  es.onerror = () => { $('run-sub').textContent = 'feed reconnecting'; };
}
function route(ev) {
  if (ev.mode === 'control') return;  // server-side ghosts are a CLI tool now; the page replays from records itself
  if (ev.mode === 'replay') { if (MODE === 'replay' && ev.run === replayRun) apply(ev, true); return; }
  // run.seen opens a tail of the run from its first line: a second tail of the same run starts the counts again (the
  // tap does the same), or every line read twice would count twice
  if (ev.run) tally(ev.kind === 'run.seen' || !TOTALS[ev.run] ? (TOTALS[ev.run] = newTotals(ev.kind === 'run.seen')) : TOTALS[ev.run], ev);
  LIVE.push(ev);
  // the buffer is capped, but a busy run (100+ agents) fills it in minutes: keep the events that mark where each stage
  // began, or the timeline loses the run's start and disappears
  if (LIVE.length > 60000) { const keep = LIVE.splice(0, 10000).filter((e) => ANCHORS.has(e.kind)); if (keep.length) LIVE.unshift(...keep); }
  lastLiveAt = ev.rx || Date.now();
  if (MODE === 'live') { apply(ev, true); if (ev.kind === 'run.seen' && S.run && S.run.name === ev.run) adoptTotals(); }   // a second tail: counters start again
}
function showMode(m) { MODE = m; document.body.classList.toggle('replay', m === 'replay'); $('mode-live').classList.toggle('on', m === 'live'); $('mode-replay').classList.toggle('on', m === 'replay'); stage.showHistory(false); if (m === 'live') idlePortal(); }
function idlePortal() { if (MODE === 'live') stage.showHistory(false); }  // a timer from the live state must not hide the archive's rack
function enterReplay() { showMode('replay'); hardReset(); }
function exitReplay() {  // back to the live channel: rebuild its state from the buffer, no animation
  closeCard(); selectSeq++; loadingRun = null; stopPlayer(); archivePath = null; ARCHIVE = null;
  for (const tr of $('run-table').querySelectorAll('tr[data-path]')) tr.classList.remove('on');
  S.ghost = null; clearTimeout(spinTimer);
  rebuildLive();
}
// the live channel's state is a function of the buffer: rebuilt without animation after a snapshot or on leaving a replay
function rebuildLive() {
  replayRun = null; showMode('live'); stage.backdrop(false);
  stage.sync(() => { reset(); tickSeq = 0; $('tick-list').innerHTML = ''; for (const e of LIVE) apply(e, false); adoptTotals(); syncStage(); });
  schedule();
}
// a hidden tab gives its connection back (browsers allow six per host); it reconnects and resyncs when shown
addEventListener('visibilitychange', () => { if (document.hidden) { if (es) { es.close(); es = null; } } else connect(); });
function sync() { stage.sync(syncStage); }
function syncStage(opts = {}) {  // bring the stage to the reduced state; with walk, every VM passes through its states as beats
  if (S.run) { stage.rise(); stage.setAgents(S.order, S.hues); if (S.host) stage.setHost(hostDesc()); }
  if (S.run) { stage.service('orchestrator'); stage.service('record'); stage.setProvider((S.spec || {}).sandbox); if (S.replay && S.replay.by === 'witness') stage.service('witness'); }
  for (const h of Object.keys(S.hosts)) stage.service(h);
  for (let i = 0; i < S.counters.hostProbesOk; i++) stage.hostProbe(true); for (let i = 0; i < S.counters.hostProbesFail; i++) stage.hostProbe(false);
  if (S.replay) stage.witnessLit(!!S.replay.match, S.replay.by || null);
  stage.recordLines(S.lines);
  if (S.image && S.run) stage.setImage(S.image);
  for (const n of S.order) { const a = agent(n); if (a.state !== 'absent') { if (opts.walk) { for (const st of ['starting', 'booted', 'ready']) if (RANK.indexOf(st) < RANK.indexOf(a.state) || a.state === 'done' || a.state === 'failed') stage.vm(n, st); } stage.vm(n, a.state === 'starting' ? 'booted' : a.state); } stage.setScore(n, a.score); for (let i = 0; i < a.probesOk; i++) stage.probe(n, true); for (let i = 0; i < a.probesFail; i++) stage.probe(n, false); }
  stage.arenaState(S.arena.state);
  if (S.gateway) for (const m of (S.gateway.models && S.gateway.models.length ? S.gateway.models : [S.gateway.mode])) stage.setModel(m);
  if (S.sealed) stage.seal(!!S.sealed.ok);
  if (S.sealed && Date.now() - S.sealedAt >= SPIN_MS && MODE === 'live') spinDown();
}
// ---- replay control: recorded runs the server can ghost into the watched root
function when(ms) { if (!ms) return ''; const d = new Date(ms); return d.toISOString().slice(5, 16).replace('T', ' '); }
function wall(ms) { return ms ? (ms >= 90000 ? Math.round(ms / 60000) + ' min' : Math.round(ms / 1000) + ' s') : ''; }
async function loadRuns() {
  if (SOURCE === 'archive') {
    try { RUNS = await loadArchiveRuns(); archiveErr = null; } catch (e) { archiveErr = e.message || String(e); if (SOURCE === 'archive') RUNS = []; }
    renderRuns(); return;
  }
  try {
    LOCAL_RUNS = await (await fetch('/api/runs')).json();
    if (SOURCE === 'local') { RUNS = LOCAL_RUNS; renderRuns(); }
  } catch (e) { setTimeout(loadRuns, 2000); }
}
// the archiver's rows (GET /v1/archive/runs?after=, paginated) in the shape the list draws; totals for the header
// archive.state: only `archived` has events to replay; `secured`/`processing` are on their way; the rest (planned,
// opted-out, dead, ...) never will. The list shows every row but only offers the replayable ones.
const archiveRow = (r) => ({ astate: (r.archive && r.archive.state) || null, events: r.archive && r.archive.events, name: r.name || r.rid, path: r.rid, rid: r.rid, world: r.world, agents: r.agents, ok: r.ok, closeReason: r.closeReason, acts: r.acts, calls: r.calls, usd: r.usd, wallMs: r.wallMs, startedAtMs: r.started || r.startedAtMs, client: r.client, model: r.model, digest: r.digest, host: r.host });
async function loadArchiveRuns() {
  if (!SRC.url) throw new Error('no archive configured · start the tap with --archive-url URL');
  const out = []; let after = '';
  for (let page = 0; page < 200; page++) {
    const res = await fetch(`${ABASE()}/runs?after=${encodeURIComponent(after)}`, { cache: 'no-store' });
    if (!res.ok) { let why = ''; try { why = (await res.json()).detail || ''; } catch (e) {} throw new Error(`archive answered ${res.status}${why ? ' · ' + why : ''}`); }
    const d = await res.json(); const rows = Array.isArray(d) ? d : (d.runs || d.rows || []);
    for (const r of rows) if (r && r.rid) out.push(archiveRow(r));
    const next = Array.isArray(d) ? null : (d.next || null); if (!next || !rows.length || next === after) break; after = String(next);
  }
  fetch(`${ABASE()}/index`, { cache: 'no-store' }).then((r) => r.ok ? r.json() : null).then((d) => { ARCHIVE_INDEX = d; renderRuns(); }).catch(() => {});
  return out;
}
function runsHint() {
  if (SOURCE !== 'archive') return 'click a run to replay it';
  if (!SRC.url) return 'no archive configured · start the tap with --archive-url URL';
  const host = SRC.url.replace(/^https?:\/\//, '');
  if (archiveErr) return `archive ${host} · ${archiveErr}`;
  const idx = ARCHIVE_INDEX || {}; const n = idx.runs != null ? idx.runs : (idx.totals || {}).runs;
  return 'click a run to replay it';   // where it comes from is the SOURCE fact above; the count is beside the title
}
async function loadSource() {   // what the tap knows, then tell it this browser's choice
  try { SRC = await (await fetch('/api/source', { cache: 'no-store' })).json(); } catch (e) {}
  if (SOURCE === 'archive') { if (!(await postSource('archive'))) { SOURCE = 'local'; try { localStorage.setItem('osviz.source', 'local'); } catch (e) {} } }
  renderSource(); loadRuns();
}
async function postSource(source) {
  try { const r = await fetch('/api/source', { method: 'POST', headers: { 'Content-Type': 'application/json' }, body: JSON.stringify({ source }), cache: 'no-store' }); const d = await r.json(); if (r.ok) SRC = d; else archiveErr = d.error || String(r.status); return r.ok; } catch (e) { archiveErr = e.message || String(e); return false; }
}
function setSource(s) {
  if (s !== 'local' && s !== 'archive') return;
  if (s === 'archive' && !SRC.url) { archiveErr = null; SOURCE = 'archive'; renderSource(); renderRuns(); return; }   // the list says what is missing
  if (s === SOURCE && (s === 'local' || RUNS.length)) return;
  SOURCE = s; try { localStorage.setItem('osviz.source', s); } catch (e) {}
  archiveErr = null; postSource(s);
  // a run picked from the other source is not in this list: leave it and show the list
  closeCard(); selectSeq++; loadingRun = null; stopPlayer(); archivePath = null; ARCHIVE = null; replayRun = null; replayEnded = true;
  RUNS = s === 'local' ? LOCAL_RUNS : []; renderRuns(); renderSource();
  if (MODE === 'replay') openArchive();
  loadRuns();
}
function renderSource() {
  $('src-local').classList.toggle('on', SOURCE === 'local'); $('src-archive').classList.toggle('on', SOURCE === 'archive');
  $('src-archive').title = SRC.url || 'no archive configured: start the tap with --archive-url URL';
  $('src-local').title = API ? 'runs on this machine, through the provider' : 'runs on this machine, through the tap';
}
$('src-local').addEventListener('click', () => setSource('local'));
$('src-archive').addEventListener('click', () => setSource('archive'));
// the past-runs list: one table, sorted by a column, the picked run marked; the same list on both pages
function renderRuns() {
  sortRuns();
  $('runs-count').textContent = RUNS.length ? `${RUNS.length}` : ''; $('runs-hint').textContent = runsHint();
  const playable = (r) => !r.astate || r.astate === 'archived';
  const label = (r) => r.astate && r.astate !== 'archived' ? (r.astate === 'secured' || r.astate === 'processing' ? 'processing' : r.astate) : null;
  $('run-table').querySelector('tbody').innerHTML = RUNS.map((r) => `<tr data-path="${esc(r.path)}" class="${r.path === archivePath ? 'on' : ''}${playable(r) ? '' : ' off'}"${playable(r) ? '' : ` title="cannot replay: archive state ${esc(r.astate)}"`}><td class="n" title="${esc(r.name)}${r.rid && r.rid !== r.name ? ' · ' + esc(r.rid) : ''}">${esc(HUD.shortId(r.rid || r.name))}</td><td>${esc(HUD.worldName(r.world) || '')}</td><td class="r">${r.agents ?? ''}</td><td class="${label(r) ? 'faint' : r.ok === false ? 'bad' : ''}">${label(r) ? esc(label(r)) : r.ok == null ? '' : r.ok ? (r.closeReason && !/^time( limit)?$/i.test(r.closeReason) ? esc(r.closeReason) : 'sealed') : 'failed'}</td><td class="r">${r.acts ?? ''}</td><td class="r">${r.calls ?? ''}</td><td class="r">${r.usd != null && Number.isFinite(Number(r.usd)) ? '$' + Number(r.usd).toFixed(3) : ''}</td><td class="r">${wall(r.wallMs)}</td><td class="r">${when(r.startedAtMs)}</td></tr>`).join('');
  for (const tr of $('run-table').querySelectorAll('tr[data-path]:not(.off)')) tr.addEventListener('click', () => selectRun(tr.dataset.path));
  for (const th of $('run-table').querySelectorAll('th[data-key]')) { th.classList.toggle('on', th.dataset.key === SORT.key); th.classList.toggle('desc', th.dataset.key === SORT.key && SORT.dir < 0); }
  $('replay-go').disabled = !RUNS.length;
}
$('run-table').addEventListener('click', (e) => { const th = e.target.closest('th[data-key]'); if (th) sortBy(th.dataset.key); });
function sortBy(key) { if (SORT.key === key) SORT.dir = -SORT.dir; else SORT = { key, dir: key === 'run' || key === 'world' || key === 'outcome' ? 1 : -1 }; renderRuns(); }
stage.onPick = (path) => selectRun(path);
const SORTKEY = { run: (r) => r.name, world: (r) => r.world || '', agents: (r) => r.agents || 0, outcome: (r) => (r.ok === false ? 'z' : '') + (r.closeReason || ''), spend: (r) => r.usd || 0, wall: (r) => r.wallMs || 0, when: (r) => r.startedAtMs || 0 };
function sortRuns() { const f = SORTKEY[SORT.key] || SORTKEY.when; RUNS.sort((a, b) => { const x = f(a), y = f(b); return (x < y ? -1 : x > y ? 1 : 0) * SORT.dir; }); }
stage.onSort = sortBy;
// ---- the inspect card: click a station or a cube, the camera moves in, the facts come out
const REPO = 'https://github.com/dmarzzz/OpenSwarm/blob/main/';
const STATION = {
  gateway: { kind: 'service', name: 'model gateway', code: 'src/rust/crates/openswarm-gateway', doc: 'src/docs/RUST_ACCOUNTING.md' },
  world: { kind: 'service', name: 'arena', code: 'src/rust/crates/openswarm-engine', doc: 'src/docs/RUST_ENGINE_BOUNDARY.md' },
  edge: { kind: 'service', name: 'edge', code: 'src/rust/crates/openswarm-edge', doc: 'src/docs/NETWORK.md' },
  orchestrator: { kind: 'service', name: 'sandbox orchestrator', code: 'src/rust/bin/openswarm/src/run.rs', doc: 'src/docs/RUST_LIFECYCLE.md' },
  witness: { kind: 'service', name: 'witness', code: 'src/rust/crates/openswarm-witness', doc: 'src/docs/RUST_RECORDING.md' },
  record: { kind: 'record', name: 'record', code: 'src/rust/crates/openswarm-record', doc: 'src/docs/RUST_RECORDING.md' },
  image: { kind: 'image', name: 'vm image', code: 'src/rust/guest', doc: 'src/docs/RUST_GUEST.md' },
};
let cardHit = null;
function bar(label, val, max, text, cls) { const w = max > 0 ? Math.max(0, Math.min(100, val / max * 100)) : 0; return `<div class="bar"><span class="bl">${esc(label)}</span><span class="bt"><i class="${cls || ''}" style="width:${w.toFixed(1)}%"></i></span><span class="bv">${esc(text)}</span></div>`; }
function agentViz(a) {
  const all = S.order.map(agent), mx = (f) => Math.max(0, ...all.map(f).filter((x) => x != null));
  const out = [];
  if (a.startMs != null || a.bootMs != null || a.readyMs != null) { out.push('<div class="sect">spin-up · vs the slowest agent</div>');
    if (a.startMs != null) out.push(bar('start', a.startMs, mx((x) => x.startMs), a.startMs + ' ms', 'dim'));
    if (a.bootMs != null) out.push(bar('boot', a.bootMs, mx((x) => x.bootMs), a.bootMs + ' ms', 'dim'));
    if (a.readyMs != null) out.push(bar('ready', a.readyMs, mx((x) => x.readyMs), a.readyMs + ' ms')); }
  if (a.ms.length) { const v = a.ms.map((c) => c.ms), top = Math.max(...v), sorted = [...v].sort((x, y) => x - y), p50 = sorted[Math.floor(sorted.length / 2)];
    out.push(`<div class="sect">model calls · latency · last ${a.ms.length}</div><div class="spark">${a.ms.map((c) => `<i class="${c.ok ? '' : 'bad'}" style="height:${top > 0 ? Math.max(4, c.ms / top * 100) : 4}%" title="${c.ms} ms"></i>`).join('')}</div><div class="cap">p50 ${p50} ms · max ${top} ms · ${a.ms.filter((c) => !c.ok).length} failed</div>`); }
  if (a.calls || a.acts || a.score) { out.push('<div class="sect">share of the run · vs the top agent</div>');
    if (a.calls) out.push(bar('calls', a.calls, mx((x) => x.calls), String(a.calls)));
    if (a.tokIn || a.tokOut) { out.push(bar('tokens in', a.tokIn, mx((x) => x.tokIn), kfmt(a.tokIn))); out.push(bar('tokens out', a.tokOut, mx((x) => x.tokOut), kfmt(a.tokOut))); }
    if (a.usd) out.push(bar('spend', a.usd, mx((x) => x.usd), '$' + a.usd.toFixed(4)));
    if (a.acts) out.push(bar('actions', a.acts, mx((x) => x.acts), String(a.acts)));
    if (a.score) out.push(bar('score', a.score, mx((x) => x.score), fmtScore(a.score) + (a.rank ? ' · rank ' + a.rank : ''))); }
  if (a.callList.length) { const rb = bodiesRecorded(); out.push(`<div class="sect">calls · newest first · ${rb === false ? 'bodies not recorded in this run' : 'click one for its prompt and response'}</div>`);
    out.push('<div class="calls">' + a.callList.slice(-20).reverse().map((c) => `<div class="call${c.call != null && cardCall === c.call ? ' on' : ''}${c.status === 200 ? '' : ' bad'}" data-call="${c.call ?? ''}"><span>#${c.call ?? '·'}</span><span>${esc(c.model || '')}</span><span>${c.status}</span><span>${kfmt(c.tokIn)} in · ${kfmt(c.tokOut)} out</span><span>${c.ms != null ? c.ms + ' ms' : ''}</span></div>`).join('') + '</div>'); }
  if (a.probesOk + a.probesFail) { const n = a.probesOk + a.probesFail; out.push('<div class="sect">isolation probes</div>', `<div class="bar"><span class="bl">probes</span><span class="bt"><i style="width:${(a.probesOk / n * 100).toFixed(1)}%"></i><i class="bad" style="width:${(a.probesFail / n * 100).toFixed(1)}%"></i></span><span class="bv">${a.probesOk} ok${a.probesFail ? ' · ' + a.probesFail + ' failed' : ''}</span></div>`); }
  return out.join('');
}
// call bodies: the record's bodies.jsonl through the provider (/v1/runs/{rid}/calls/{call}) or the tap (/api/callbody)
let cardCall = null;
function bodiesRecorded() { const g = (S.plan && S.plan.gateway) || null; return g && g.recordBodies != null ? !!g.recordBodies : null; }
function currentRunRef() { return MODE === 'replay' ? archivePath : (API ? (window.__v1 && window.__v1.focus) : S.runPath); }
async function openCallBody(agentName, call) {
  const box = $('card-body'); cardCall = call; schedule();
  const ref = currentRunRef(); if (!ref) { box.innerHTML = '<div class="note">no run reference yet</div>'; return; }
  const fromArchive = MODE === 'replay' && SOURCE === 'archive';
  const url = fromArchive ? `${ABASE()}/runs/${encodeURIComponent(ref)}/calls/${call}` : API ? `/v1/runs/${encodeURIComponent(ref)}/calls/${call}` : `/api/callbody?path=${encodeURIComponent(ref)}&call=${call}`;
  box.innerHTML = `<div class="note">call #${call} · loading</div>`;
  let res, data; try { res = await fetch(url, { cache: 'no-store' }); data = await res.json(); } catch (e) { box.innerHTML = `<div class="note">call #${call} · ${esc(e.message || e)}</div>`; return; }
  if (cardCall !== call) return;
  if (!res.ok) { const why = (data && data.error) || res.status; box.innerHTML = `<div class="note">call #${call} · ${why === 'not recorded' ? 'bodies not recorded' + (data && data.why ? ' · ' + esc(String(data.why)) : ' for this run') : why === 'not yet' ? 'not settled yet' : esc(String(why))}</div>`; return; }
  const pretty = (v) => v == null ? '' : typeof v === 'string' ? v : JSON.stringify(v, null, 2);
  // a streamed response is the SSE text as received; the assembled view shows the final response object from it
  const assembled = (v) => { if (typeof v !== 'string' || !/^(data|event):/m.test(v)) return null; let last = null; for (const line of v.split('\n')) { if (!line.startsWith('data:')) continue; try { const d = JSON.parse(line.slice(5)); if (d && (d.type === 'response.completed' || d.type === 'response.done') && d.response) last = d.response; else if (d && d.object === 'chat.completion') last = d; } catch (e) {} } return last; };
  const resp = data.responseBody, asm = assembled(resp);
  const tr = data.truncated || {};
  box.innerHTML = `<div class="note">call #${data.call} · ${esc(data.model || '')} · ${esc(data.route || '')} · ${data.t ? hms(data.t) : ''}</div>
    <div class="bh">request${tr.request ? ' · truncated at 1 MiB' : ''}</div><pre>${esc(pretty(data.requestBody))}</pre>
    <div class="bh">response${tr.response ? ' · truncated at 1 MiB' : ''}${asm ? ' · <a href="#" class="raw">assembled · show as received</a>' : ''}</div><pre class="resp">${esc(resp == null ? '(none: the call was refused)' : asm ? pretty(asm) : pretty(resp))}</pre>`;
  const raw = box.querySelector('a.raw'); if (raw) raw.addEventListener('click', (e) => { e.preventDefault(); const pre = box.querySelector('pre.resp'); const showingRaw = raw.dataset.raw === '1'; raw.dataset.raw = showingRaw ? '' : '1'; pre.textContent = showingRaw ? pretty(asm) : pretty(resp); raw.textContent = showingRaw ? 'assembled · show as received' : 'as received · show assembled'; });
  box.scrollIntoView({ block: 'start', behavior: 'smooth' });
}
$('card-viz').addEventListener('click', (e) => { const row = e.target.closest('.call[data-call]'); if (!row || !cardHit || !cardHit.agent || row.dataset.call === '') return; openCallBody(cardHit.agent, +row.dataset.call); });
// per-agent performance from the data API (/v1/perf/summary?by=agent&run=…), one fetch per run and metric, refreshed every 30 s
const PERF_METRICS = [['agent', 'think_ms', 'deciding time'], ['gateway', 'model_rtt_ms', 'model round trip'], ['edge', 'request_ms', 'edge request']];
const perfCache = new Map();
function perfFor(rid) {
  if (!API || !rid || (MODE === 'replay' && SOURCE === 'archive')) return null;   // the local provider knows nothing of an archived run
  let c = perfCache.get(rid);
  if (!c || (Date.now() - c.at > 30000 && !c.inflight)) {
    c = c || { at: 0, rows: {}, inflight: false }; perfCache.set(rid, c); c.inflight = true;
    Promise.all(PERF_METRICS.map(async ([comp, met, label]) => { try { const r = await fetch(`/v1/perf/summary?by=agent&run=${encodeURIComponent(rid)}&component=${comp}&metric=${met}`, { cache: 'no-store' }); if (!r.ok) { c.rows[met] = null; return; } const d = await r.json(); const m = (d.metrics || []).find((x) => x.metric === met) || null; c.rows[met] = m ? { label, unit: m.unit, by: m.by || {} } : null; } catch (e) { c.rows[met] = null; } }))
      .then(() => { c.at = Date.now(); c.inflight = false; schedule(); });
  }
  return c;
}
function perfViz(name) {
  const c = perfFor(currentRunRef()); if (!c || !c.at) return '';
  const fmt = (v, unit) => unit === 'ms' && v >= 1000 ? (v / 1000).toFixed(1) + ' s' : Math.round(v) + ' ' + unit;
  const out = []; const row = (label, g, unit) => `<div class="bar perf"><span class="bl">${esc(label)}</span><span class="bv">p50 ${fmt(g.p50, unit)} · p95 ${fmt(g.p95, unit)} · max ${fmt(g.max, unit)} · n ${g.n}</span><span class="bt"><i style="width:${g.max > 0 ? Math.min(100, g.p50 / g.max * 100).toFixed(1) : 0}%"></i><i class="dim" style="width:${g.max > 0 ? Math.min(100, (g.p95 - g.p50) / g.max * 100).toFixed(1) : 0}%"></i></span></div>`;
  for (const [, met, label] of PERF_METRICS) { const m = c.rows[met]; if (!m) continue; const g = m.by[name] || m.by['local/' + name]; if (!g) continue; out.push(row(label, g, m.unit)); }
  return out.length ? '<div class="sect">this agent · data API · bar: p50 solid, to p95 dim, of max</div>' + out.join('') : '';
}
function fillCard(hit) {
  const rows = [], links = []; let kind = '', name = '', viz = '';
  if (hit.agent) {
    const a = agent(hit.agent); kind = 'agent · microvm'; name = hit.agent;
    rows.push(['state', a.state], ['slot', a.slot ?? ''], ['client', (S.spec || {}).client || ''], ['model', a.model || (S.spec || {}).model || ''], ['actions', a.acts], ['messages', a.messages || 0], ['model calls', `${a.calls} · ${money(a.usd, a.priced)}`], ['score', a.score ? `${fmtScore(a.score)} · rank ${a.rank}` : '']);
    if (a.episode) { const e = a.episode; const mb = (b) => b == null ? '' : b >= 1 << 30 ? (b / (1 << 30)).toFixed(2) + ' GB' : b >= 1 << 20 ? (b / (1 << 20)).toFixed(1) + ' MB' : Math.round(b / 1024) + ' KB';
      rows.push(['episode', [e.exit != null ? 'exit ' + e.exit : (e.signal ? 'signal ' + e.signal : 'ended'), e.episodes > 1 ? e.episodes + ' launches' : '', e.durationMs != null ? (e.durationMs / 1000).toFixed(1) + ' s' : '', e.peakMemBytes != null ? 'peak ' + mb(e.peakMemBytes) : '', e.cpuUs != null ? 'cpu ' + (e.cpuUs / 1e6).toFixed(2) + ' s' : '', e.oomKills ? e.oomKills + ' oom kills' : '', e.why || ''].filter(Boolean).join(' · ')]); }
    if (S.image) rows.push(['image', (S.image.reference || '') + ' · ' + String(S.image.digest || '').replace('sha256:', '').slice(0, 16), 'mono']);
    viz = agentViz(a) + perfViz(hit.agent);
    links.push(['guest runner', REPO + 'src/rust/guest'], ['lifecycle', REPO + 'src/docs/RUST_LIFECYCLE.md']);
  } else if (hit.station && STATION[hit.station]) {
    const st = STATION[hit.station]; kind = st.kind; name = st.name;
    if (hit.station === 'gateway') rows.push(['mode', (S.gateway || {}).mode || ''], ['models', ((S.gateway || {}).models || []).join(', ')], ['calls', S.counters.calls], ['in flight', S.counters.inflight], ['spend', S.counters.calls ? money(S.counters.usd, S.counters.priced) : ''], ['cap', S.gateway && S.gateway.totalUsd != null ? '$' + S.gateway.totalUsd : ''], ['tokens', `${S.counters.tokIn} in · ${S.counters.tokOut} out`]);
    else if (hit.station === 'world') rows.push(['world', S.run ? S.run.world : ''], ['seed', S.run ? S.run.seed : ''], ['state', S.arena.state], ['game', mmss(S.arena.gameMs || 0)], ['actions', S.counters.acts], ['act p95', S.stats && S.stats.actP95Ms ? S.stats.actP95Ms.toFixed(0) + ' ms' : ''], ['close', S.arena.closeReason || '']);
    else if (hit.station === 'edge') rows.push(['requests', S.counters.edge], ['rate', S.stats ? (S.stats.requestsPerS || 0).toFixed(1) + '/s' : '']);
    else if (hit.station === 'witness') rows.push(['verdict', S.replay ? (S.replay.match ? 'match' : 'mismatch') : 'pending'], ['events', S.replay ? S.replay.events : ''], ['inputs', S.replay ? S.replay.inputs : '']);
    else if (hit.station === 'record') rows.push(['lines', S.lines], ['format', (S.run && S.run.recordFormat) ? `${S.run.recordFormat.name}/${S.run.recordFormat.version}` : 'openswarm-run/1'], ['sealed', S.sealed ? (S.sealed.ok ? 'ok' : 'failed: ' + S.sealed.why) : 'not yet'], ['commit', S.sealed && S.sealed.commit ? S.sealed.commit.slice(0, 12) : '', 'mono']);
    else if (hit.station === 'image') rows.push(['reference', (S.image || {}).reference || ''], ['digest', String((S.image || {}).digest || ''), 'mono'], ['runtime', (S.image || {}).runtime || (S.spec || {}).sandbox || '']);
    else rows.push(['host', (S.host || {}).name || ''], ['sandbox', (S.spec || {}).sandbox || '']);
    links.push(['code', REPO + st.code], ['design', REPO + st.doc]);
  } else return false;
  $('card-kind').textContent = kind; $('card-name').textContent = name;
  $('card-rows').innerHTML = rows.filter((r) => r[1] !== '' && r[1] != null).map((r) => `<dt>${r[0]}</dt><dd class="${r[2] || ''}">${esc(String(r[1]))}</dd>`).join('');
  $('card-viz').innerHTML = viz;
  $('card-links').innerHTML = links.map((l) => `<a href="${l[1]}" target="_blank" rel="noopener">${l[0]} ↗</a>`).join('');
  return true;
}
function openCard(hit) {
  if (!hit || !fillCard(hit)) { closeCard(); return; }
  if (!cardHit || cardHit.agent !== hit.agent || cardHit.station !== hit.station) { cardCall = null; $('card-body').innerHTML = ''; }
  cardHit = hit; $('card').classList.remove('hidden'); stage.focus(hit); setFocus(hit.agent || null); schedule();
}
function closeCard() { cardHit = null; cardCall = null; $('card-body').innerHTML = ''; setFocus(null); schedule(); if ($('card').classList.contains('hidden')) return; $('card').classList.add('hidden'); stage.unfocus(); }
stage.onStation = openCard; stage.onMiss = closeCard; $('card-close').addEventListener('click', closeCard);
// an archived run: rises in place in its sealed state; play replays it from its record at the chosen speed
let selectSeq = 0, loadingRun = null, loadingRow = null;
async function selectRun(path) {
  if (!path) return;
  stopPlayer();
  // the record is fetched first; the page only enters the run once it has it. A newer pick, or leaving replay, while the
  // fetch is in flight wins: this one is dropped (selectSeq), so a stale load can never flip the page back into a run
  // the pick is answered at once: the list glides away, the word says LOADING with the run's facts, and the machine
  // gathers a core (a run arriving) that becomes the replay's first stage. No spinner in the row.
  const token = ++selectSeq; const r = RUNS.find((x) => x.path === path); loadingRun = r ? r.name : path.split('/').pop(); loadingRow = r || null; archivePath = path; schedule(); renderRuns();
  let events = null, loadError = null;
  try {
    if (SOURCE === 'archive') events = await (await v1mod()).loadRun(ABASE(), path, loadingRun, 'archive');   // the archiver, through the tap
    else if (window.__archiveLoader) events = await window.__archiveLoader(path);
    else {
      const response = await fetch('/api/runlog?path=' + encodeURIComponent(path));
      const body = await response.json();
      if (!response.ok) throw new Error(body.error || `HTTP ${response.status}`);
      events = body;
    }
  } catch (e) { events = null; loadError = e && e.message || String(e); }
  if (token !== selectSeq) return;
  loadingRun = null; loadingRow = null;
  if (!Array.isArray(events) || !events.length) { archivePath = null; renderRuns(); window.__fail('replay: ' + (loadError || 'could not load that run')); schedule(); return; }
  ARCHIVE = events; archivePath = path; replayRun = r ? r.name : path.split('/').pop();
  showMode('replay'); stage.showHistory(false); stage.backdrop(false);
  for (const tr of $('run-table').querySelectorAll('tr[data-path]')) tr.classList.toggle('on', tr.dataset.path === path);
  // a picked run plays from its first event: the waiting footprint hands over, the block rises, the guests come up,
  // the arena opens, the lights fly, the seal lands. One sequence, in record order, paced by the record clock.
  playArchive();
}
let spanCache = null;
function archiveSpan() {  // the record's time axis: created (or the first in-window event) to sealed, with marks at open and close
  if (!ARCHIVE || !ARCHIVE.length) return null;
  if (spanCache && spanCache.src === ARCHIVE) return spanCache;
  const created = ARCHIVE.find((e) => e.kind === 'run.created'), sealed = ARCHIVE.find((e) => e.kind === 'run.sealed');
  const inWin = ARCHIVE.filter((e) => e.kind === 'agent.act' || e.kind === 'gateway.call' || e.kind === 'arena.stats' || e.kind === 'vm.probe').map((e) => e.t).filter(Boolean);
  const start = (created && created.t) || (inWin.length ? Math.min(...inWin) : ARCHIVE[0].t), end = (sealed && sealed.t) || (inWin.length ? Math.max(...inWin) : start);
  const pt = (e, last) => (e.t && e.t >= start - 60000 && e.t <= end + 60000) ? e.t : last;
  let prev = start; const timed = ARCHIVE.map((e, i) => { prev = pt(e, prev); return { e, t: prev, i }; });
  const marks = []; for (const x of timed) { if (x.e.kind === 'arena.open') marks.push({ kind: 'open', t: x.t }); else if (x.e.kind === 'arena.closed') marks.push({ kind: 'close', t: x.t }); }
  return (spanCache = { src: ARCHIVE, start, end, timed, marks });
}
// the player: record time, paced by wall time x speed; gaps over 8 s in the record are skipped. `from` starts it
// part-way (the state up to there is applied silently first); `paused` leaves it standing at that point.
function playArchive(opts = {}) {
  const span = archiveSpan(); if (!span) return;
  if (opts.from == null && player && player.paused) { player.paused = false; player.wall0 = performance.now() - player.elapsedAt; player.timer = setInterval(player.tick, 50); schedule(); return; }  // resume
  stopPlayer();
  const speed = +$('replay-speed').value || 4; stage.setTimeScale(speed);
  const from = opts.from != null ? opts.from : span.start;
  hardReset(); replayEnded = false;
  let i = 0;
  if (from > span.start) { stage.mute(() => { reset(); tickSeq = 0; $('tick-list').innerHTML = ''; while (i < span.timed.length && span.timed[i].t <= from) { apply(span.timed[i].e, false); i++; } }); syncStage(); }
  const P = { speed, i, offset: 0, lastT: from, pos0: from, wall0: performance.now(), elapsedAt: 0, paused: false, timer: null };
  P.tick = () => { try {
    const elapsed = (performance.now() - P.wall0) * speed; P.elapsedAt = performance.now() - P.wall0;
    while (P.i < span.timed.length) {
      const e = span.timed[P.i].e; const et = span.timed[P.i].t;
      const gap = et - P.lastT; if (gap > 8000) P.offset += gap - 8000;
      if (et - P.pos0 - P.offset > elapsed) break;
      P.lastT = Math.max(P.lastT, et); apply(e, true); P.i++;
    }
    schedule();
    if (P.i >= span.timed.length) { stopPlayer(); replayEnded = true; schedule(); }
  } catch (e) { window.__err = String(e) + ' | ' + (e.stack || '').split('\n')[1]; stopPlayer(); } };
  player = P;
  if (opts.paused) P.paused = true; else P.timer = setInterval(P.tick, 50);
  schedule();
}
function playerPos() {  // the record time the replay stands at
  const span = archiveSpan(); if (!span) return 0;
  if (player) { const el = player.paused ? player.elapsedAt : (performance.now() - player.wall0); return Math.min(span.end, player.pos0 + el * player.speed + player.offset); }
  return replayEnded ? span.end : span.start;
}
function seekTo(frac) { const span = archiveSpan(); if (!span) return; const wasPlaying = !!player && !player.paused; playArchive({ from: span.start + Math.max(0, Math.min(1, frac)) * (span.end - span.start), paused: !wasPlaying }); }
function pausePlayer() { if (player && !player.paused) { clearInterval(player.timer); player.timer = null; player.paused = true; schedule(); } }
function stopPlayer() { if (player) { clearInterval(player.timer); player = null; } stage.setTimeScale(1); }
async function replay() {
  if (player && !player.paused) { pausePlayer(); return; }
  if (!archivePath) { if (RUNS.length) await selectRun(RUNS[0].path); else return; }
  playArchive();
}
$('replay-go').addEventListener('click', replay);
$('mode-live').addEventListener('click', exitReplay);
$('mode-replay').addEventListener('click', () => { if (MODE !== 'replay' || replayRun) openArchive(); });
$('prev-runs').addEventListener('click', openArchive);
function openArchive() {  // into the archive: the live stage sinks, the list comes up
  closeCard(); selectSeq++; loadingRun = null; stopPlayer(); archivePath = null; ARCHIVE = null; replayRun = null; replayEnded = true;
  stage.sync(() => { reset(); tickSeq = 0; $('tick-list').innerHTML = ''; }); stage.sink(); showMode('replay'); stage.backdrop(true); stage.view('home'); schedule();
}
$('tick-toggle').addEventListener('click', toggleLog);
$('reset-view').addEventListener('click', () => stage.resetView());
$('world-toggle').addEventListener('click', () => { const open = $('world-body').classList.toggle('hidden'); $('world-toggle').textContent = open ? 'expand' : 'collapse'; });
const SPEEDS = [1, 2, 4, 8, 16];
$('speed-btn').addEventListener('click', () => { const sel = $('replay-speed'); const i = SPEEDS.indexOf(+sel.value); sel.value = String(SPEEDS[(i + 1) % SPEEDS.length]); sel.dispatchEvent(new Event('change')); if (player) { const was = player.paused; const span = archiveSpan(); if (span) playArchive({ from: playerPos(), paused: was }); } schedule(); });
function toggleLog() { const open = document.body.classList.toggle('log-open'); $('tick-toggle').innerHTML = (open ? 'collapse' : 'expand') + '<kbd>t</kbd>'; $('ticker').classList.remove('sized'); try { localStorage.removeItem('osviz.logH'); } catch {} }
// the log's top edge drags: up for more lines, down for fewer; the height sticks per browser
(() => { const box = $('ticker'), grip = box.querySelector('.grip'); if (!grip) return;
  const setH = (px) => { px = Math.max(0, Math.min(innerHeight * 0.8, px)); box.style.setProperty('--log-px', px + 'px'); box.classList.add('sized'); return px; };
  try { const h = +localStorage.getItem('osviz.logH'); if (h > 0) setH(h); } catch {}
  grip.addEventListener('pointerdown', (e) => { e.preventDefault(); grip.setPointerCapture(e.pointerId); box.classList.add('resizing');
    const y0 = e.clientY, h0 = $('tick-list').getBoundingClientRect().height; let h = h0;
    const move = (ev) => { h = setH(h0 + (y0 - ev.clientY)); };
    const up = () => { grip.removeEventListener('pointermove', move); grip.removeEventListener('pointerup', up); box.classList.remove('resizing'); try { localStorage.setItem('osviz.logH', String(Math.round(h))); } catch {} };
    grip.addEventListener('pointermove', move); grip.addEventListener('pointerup', up); });
})();
loadSource(); setInterval(loadRuns, 30000);
// the top row's height is a CSS variable, so whatever hangs under it (card, build, runs) never crosses it
{ const top = $('top'); if (top && top !== NONE) { const m = () => document.documentElement.style.setProperty('--top-h', top.offsetHeight + 'px'); new ResizeObserver(m).observe(top); m(); } }
addEventListener('keydown', (e) => { if (e.target.tagName === 'INPUT' || e.target.tagName === 'SELECT' || e.target.tagName === 'BUTTON') return; if (e.key === 'r') stage.resetView(); if (e.key === 'l') stage.toggleLabels(); if (e.key === 't') toggleLog(); if (e.key === 'p' && e.target.tagName !== 'SELECT') replay(); if (e.key === 'Escape') { if (!$('card').classList.contains('hidden')) closeCard(); else exitReplay(); } });
if (API) { v1Load.then((m) => m.start(API, window.__viz)).catch((e) => window.__fail('v1 feed: ' + (e && e.message || e))); } else connect();
window.__ready(); console.log('viz: booted at', Math.round(performance.now()), 'ms', TEXT ? 'text' : '3d');
window.__viz = { ctx: () => lastCtx, S: () => S, LIVE: () => LIVE, mode: () => MODE, stage, es: () => es && es.readyState, render, dirty: () => dirty, selectRun, playArchive, stopPlayer, runs: () => RUNS, player: () => player, archive: () => ARCHIVE,
  // feed hooks for an external driver (web/v1.js): same shapes the tap sends
  ingest: (ev) => { route(ev); schedule(); },
  snapshot: (events) => { TOTALS = {}; LIVE = events.filter((e) => e.mode === 'live' || !e.mode); lastLiveAt = LIVE.length ? LIVE[LIVE.length - 1].rx || LIVE[LIVE.length - 1].t : 0; gotSnapshot = true; clearTimeout(watchdog); if (MODE === 'live') rebuildLive(); },
  hostInfo: (h) => { hostProfile = h || {}; if (S.run) stage.setHost(hostDesc()); schedule(); },
  setRuns: (rows) => { LOCAL_RUNS = rows; if (SOURCE === 'local') { RUNS = rows; renderRuns(); } },
  source: () => SOURCE, setSource, archiveIndex: () => ARCHIVE_INDEX,
  setArchive: () => {},   // the loader returns the events; selectRun decides whether that load still applies
  connected: (on) => { externalConnected = on; },
  // the text page's hooks
  openCard, closeCard, cardHit: () => cardHit, seek: seekTo, span: archiveSpan, pos: playerPos, exitReplay, openArchive, toggleLog, loading: () => loadingRun };
