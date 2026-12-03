// text.js (UI-0001): the text page's own piece on top of app.js and hud.js: the machine set in type. The host tier as
// service rows, the edge as a row of doorways, the agents as a grid of squares, the model provider outside the
// machine. A square here and a cube on the 3D page read the same mode (hud.js agentMode), so they always agree.
// Amber still means energy; nothing glows. Clicking a part opens the same card as the 3D page.
import { deriveStage, agentMode, serviceMode, ridOf } from './hud.js?v=ui1';
const $ = (id) => document.getElementById(id);
const esc = (s) => String(s ?? '').replace(/[&<>"]/g, (c) => ({ '&': '&amp;', '<': '&lt;', '>': '&gt;', '"': '&quot;' }[c]));
const mmss = (ms) => { const s = Math.max(0, Math.floor((ms || 0) / 1000)); return `${String(Math.floor(s / 60)).padStart(2, '0')}:${String(s % 60).padStart(2, '0')}`; };
const WORDS = { none: '', forming: 'starting', up: 'up', lit: 'working', done: 'done', down: 'exited' };
let last = '';
function render() {
  const viz = window.__viz; if (!viz || !viz.ctx || !viz.ctx()) return; const c = viz.ctx(), S = c.S, st = c.stage || deriveStage(c);
  const run = !!c.hasRun && !['awaiting', 'nosignal', 'archive'].includes(st), now = performance.now();
  if (st === 'archive') { if (last !== 'archive') { $('machine').innerHTML = ''; $('machine').className = ''; last = 'archive'; } return; }
  const n = run ? S.order.length : 50;
  const modes = Array.from({ length: n }, (_, i) => run ? agentMode(S, S.order[i], now) : 'dot');
  const count = (m) => modes.filter((x) => x === m).length;
  const k = S.counters;
  const meta = { gateway: k.calls ? `calls ${k.calls.toLocaleString()}   spend ${k.priced ? '$' + k.usd.toFixed(2) : 'unpriced'}` : '', world: S.run ? `${S.arena.state}${S.arena.state === 'open' ? '   game clock ' + mmss(c.gameMs) : ''}` : '',
    witness: S.replay ? (S.replay.match ? 'all events match' : 'mismatch') : S.arena.state === 'closed' ? 'replaying' : '' };
  const svcs = ['gateway', 'world', 'witness'].map((nm) => [nm, serviceMode(S, nm, st)]).filter(([, m]) => m !== 'none');
  const line = { awaiting: `${n} slots, empty`, nosignal: `${n} slots`, preparing: `${n} slots, empty`, services: `${n} slots, empty`,
    agents: `ready ${count('ready') + count('act')}   booting ${count('boot')}   not started ${count('dot')}`, playing: `playing ${n}   acting now ${count('act')}`,
    sealing: `finished ${count('done')}   still playing ${count('ready') + count('act')}`, sealed: `finished ${n}`, failed: `failed ${count('failed')}   finished ${count('done')}` }[st] || '';
  const energy = { nosignal: 'no signal', awaiting: 'waiting for a run', preparing: '● run received', services: '● starting services', agents: '● agents booting', playing: c.mode === 'replay' ? 'replay' : 'on air', sealing: 'sealing', sealed: 'sealed', failed: 'failed' }[st] || '';
  const gw = S.gateway || {}, m0 = String((gw.models || [])[0] || ''), mock = /mock/i.test(String(gw.mode || '') + m0);
  const provider = run && ['agents', 'playing', 'sealing', 'sealed', 'failed'].includes(st);
  const doors = st === 'agents' || st === 'playing';
  const name = (S.host && (S.host.name || S.host.host)) || 'this machine';
  const html = `
  <div class="mhead"><span class="mname">${esc(name)}</span><span class="energy">${esc(energy)}</span></div>
  <div class="tier host"><div class="tname">host · trusted</div>
    ${svcs.length ? svcs.map(([nm, m]) => `<div class="svc ${m}" data-station="${nm}"><i></i><span class="n">${nm}</span><span class="w">${WORDS[m] || ''}</span><span class="meta">${esc(meta[nm] || '')}</span></div>`).join('') : '<div class="empty">no services yet · they start when a run arrives</div>'}</div>
  <div class="edge ${doors ? 'lit' : ''}"><div class="tname">edge<span class="long">&nbsp;· one vsock per agent</span></div><div class="doors">${'<b></b>'.repeat(10)}</div></div>
  <div class="tier agents"><div class="tname"><span>agents · untrusted<span class="long"> guests</span></span> <span class="cnt">${esc(line)}</span></div>
    <div class="grid" style="--cols:${modes.length <= 50 ? 10 : modes.length <= 200 ? 20 : 25}">${modes.map((m, i) => `<i class="${m}"${run ? ` data-agent="${esc(S.order[i])}" title="${esc(S.order[i])}"` : ''}></i>`).join('')}</div></div>
  ${provider ? `<div class="out ${st === 'playing' ? 'lit' : ''}"><div class="tname">outside the machine</div><div class="svc"><i></i><span class="n">${mock ? 'mock model' : 'model provider'}</span><span class="w">${st === 'playing' ? 'in use' : 'idle'}</span><span class="meta">${esc(mock ? 'inside the gateway · no outside calls' : m0 ? m0 + '   via the gateway' : 'via the gateway')}</span></div></div>` : ''}`;
  if (html !== last) { last = html; $('machine').innerHTML = html; $('machine').className = 'm-' + st; }
}
$('machine').addEventListener('click', (e) => { const el = e.target.closest('[data-agent],[data-station]'); if (!el || !window.__viz) return; window.__viz.openCard(el.dataset.agent ? { agent: el.dataset.agent } : { station: el.dataset.station }); });
(window.__renderHooks = window.__renderHooks || []).push(render);
setInterval(render, 400);   // acting squares fade back on their own
