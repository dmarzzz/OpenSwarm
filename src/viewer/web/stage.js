// stage.js (UI-0001): one machine, drawn as the state of its run. app.js reduces events and hands this stage a
// context after every render (setCtx); the scene eases toward what that state says, so nothing pops and the camera
// never cuts. Events that are moments (an act, a model call, a message) arrive as calls and fly as orbs. Solids are
// shaded and occlude; only energy is bright enough to bloom (threshold 1.0). Names are painted on the parts they name.
import * as THREE from 'three';
import { EffectComposer } from 'three/addons/postprocessing/EffectComposer.js';
import { RenderPass } from 'three/addons/postprocessing/RenderPass.js';
import { UnrealBloomPass } from 'three/addons/postprocessing/UnrealBloomPass.js';
import { OutputPass } from 'three/addons/postprocessing/OutputPass.js';
import { agentMode, serviceMode } from './hud.js?v=ui1';

const C = { ground: '#070706', ink: '#ece6da', dim: '#a19b8f', faint: '#5f5b53', amber: '#f0b44c', hot: '#ffe2a6', fault: '#e0745f' };
const hdr = (c, k) => new THREE.Color(c).multiplyScalar(k);
const REDUCED = matchMedia('(prefers-reduced-motion: reduce)').matches;
const ease = (cur, tgt, dt, rate = 4) => cur + (tgt - cur) * (1 - Math.exp(-rate * dt));
// the machine (world units): platform half-width, half-depth, thickness; volume height; the edge wall; services row
const PW = 6, PD = 4.2, PH = 0.4, VH = 4.6, EZ = -0.55, SZ = -2.5;
const SERV = [['witness', -3.2], ['world', 0], ['gateway', 3.2]], GX = 3.2;
const FLAT = [-Math.PI / 2, 0, 0], FRONT = [0, 0, 0];

function seeded(s) { return () => (s = (s * 16807) % 2147483647) / 2147483647; }

export class Stage {
  constructor(host) {
    this.host = host; this.ctx = null; this.ts = 1; this.muted = 0; this.focusName = null; this.orbs = []; this.slots = []; this.slotKey = '';
    this.onPick = null; this.onSort = null; this.onStation = null; this.onMiss = null; this.t = 0; this.compact = innerWidth < 640;
    this.v = { glow: 1.8, ink: 0, dash: 0, pool: 1, collapse: 0, core: 0, sealed: 0, sweep: 0, names: 0, provider: 0, provLit: 0, doors: 0, ring: 0, wave: 0 };
    const r = this.renderer = new THREE.WebGLRenderer({ antialias: true, powerPreference: 'high-performance' });
    // the browser can drop the GPU context (memory pressure, a big scene, a sleeping laptop): never leave a black page.
    // Say so, offer the text view, and reload into 3D when the browser gives the context back.
    r.domElement.addEventListener('webglcontextlost', (e) => { e.preventDefault(); document.body.classList.add('gl-lost'); });
    r.domElement.addEventListener('webglcontextrestored', () => { location.reload(); });
    r.setPixelRatio(Math.min(devicePixelRatio, 2)); r.toneMapping = THREE.ACESFilmicToneMapping; host.appendChild(r.domElement);
    const scene = this.scene = new THREE.Scene(); scene.background = new THREE.Color(C.ground); scene.fog = new THREE.Fog(C.ground, 34, 78);
    this.camera = new THREE.PerspectiveCamera(22, 1, 0.1, 400);
    scene.add(new THREE.HemisphereLight('#e9e2d2', '#0a0908', 0.55));
    const key = new THREE.DirectionalLight('#fff1dc', 1.25); key.position.set(-6, 14, 9); scene.add(key);
    this.rim = new THREE.DirectionalLight(C.amber, 0.3); this.rim.position.set(8, 3, -6); scene.add(this.rim);
    this.ray = new THREE.Raycaster(); this.pickables = [];
    this.build();
    this.composer = new EffectComposer(r); this.composer.addPass(new RenderPass(scene, this.camera));
    this.bloom = new UnrealBloomPass(new THREE.Vector2(256, 256), 0.7, 0.5, 1.0); this.composer.addPass(this.bloom); this.composer.addPass(new OutputPass());
    r.domElement.addEventListener('pointerdown', (e) => { this.down = [e.clientX, e.clientY]; });
    r.domElement.addEventListener('pointerup', (e) => { if (!this.down || Math.hypot(e.clientX - this.down[0], e.clientY - this.down[1]) > 6) return; const hit = this.pick(e); if (hit) { if (this.onStation) this.onStation(hit); } else if (this.onMiss) this.onMiss(); });   // a click on empty space closes the card
    r.domElement.addEventListener('pointermove', (e) => { const hit = this.pick(e); r.domElement.style.cursor = hit ? 'pointer' : ''; });
    addEventListener('resize', () => this.frame()); if (window.visualViewport) visualViewport.addEventListener('resize', () => this.frame());
    new ResizeObserver(() => this.frame()).observe(document.documentElement);
    this.frame(); this.last = performance.now();
    const loop = () => { requestAnimationFrame(loop); if (document.hidden) return; const now = performance.now(); const dt = Math.min(0.1, (now - this.last) / 1000); this.last = now; this.tick(dt); };
    loop();
    // anything app.js asks of a stage that this one has no use for is a no-op
    return new Proxy(this, { get: (t, k) => (k in t ? t[k] : () => {}) });
  }

  // ---- materials and shapes
  solid(c = '#1b1a17', o = {}) { return new THREE.MeshStandardMaterial({ color: c, roughness: 0.82, metalness: 0.05, ...o }); }
  glowMat(c, k, op = 1) { return new THREE.MeshBasicMaterial({ color: hdr(c, k), transparent: true, opacity: op, depthWrite: false, toneMapped: false }); }
  edges(geo, c, op) { return new THREE.LineSegments(new THREE.EdgesGeometry(geo, 20), new THREE.LineBasicMaterial({ color: c, transparent: true, opacity: op })); }
  box(w, h, d, mat, x, y, z, parent = this.scene) { const m = new THREE.Mesh(new THREE.BoxGeometry(w, h, d), mat); m.position.set(x, y + h / 2, z); parent.add(m); return m; }
  paint(text, height, pos, rot, o = {}) {   // a name on a surface: a text texture on a plane; repaint() changes it
    const m = new THREE.Mesh(new THREE.PlaneGeometry(1, 1), new THREE.MeshBasicMaterial({ transparent: true, depthWrite: false, toneMapped: false, opacity: 1 }));
    m.position.copy(pos); m.rotation.set(...rot); this.scene.add(m);
    m.repaint = (t) => {
      if (m.text === t) return; m.text = t; const px = 128, font = `${o.weight || 400} ${px}px "IBM Plex Mono", ui-monospace, Menlo, monospace`;
      const cv = document.createElement('canvas'), g = cv.getContext('2d'); g.font = font;
      const track = px * (o.track ?? 0.16), chars = [...String(t).toUpperCase()];
      cv.width = Math.max(2, Math.ceil(chars.reduce((a, ch) => a + g.measureText(ch).width + track, 0) + px * 0.2)); cv.height = Math.ceil(px * 1.4);
      g.font = font; g.fillStyle = o.color || C.dim; g.textBaseline = 'middle';
      let x = px * 0.1; for (const ch of chars) { g.fillText(ch, x, cv.height / 2); x += g.measureText(ch).width + track; }
      if (m.material.map) m.material.map.dispose();
      const tex = new THREE.CanvasTexture(cv); tex.anisotropy = this.renderer.capabilities.getMaxAnisotropy(); tex.colorSpace = THREE.SRGBColorSpace; m.material.map = tex; m.material.needsUpdate = true;
      const hgt = height * cv.height / px, wid = hgt * cv.width / cv.height; m.scale.set(wid, hgt, 1);
      m.geometry.dispose(); m.geometry = new THREE.PlaneGeometry(1, 1); m.geometry.translate(o.anchor === 'l' ? 0.5 : o.anchor === 'r' ? -0.5 : 0, 0, 0);
    };
    m.repaint(text); return m;
  }
  tubeEdges(w, h, d, cy, r, mat) {
    const g = new THREE.Group(), hw = w / 2, hh = h / 2, hd = d / 2, P = [];
    for (const y of [-hh, hh]) for (const z of [-hd, hd]) P.push([[-hw, y, z], [hw, y, z]]);
    for (const x of [-hw, hw]) for (const z of [-hd, hd]) P.push([[x, -hh, z], [x, hh, z]]);
    for (const x of [-hw, hw]) for (const y of [-hh, hh]) P.push([[x, y, -hd], [x, y, hd]]);
    for (const [a, b] of P) { const va = new THREE.Vector3(...a), vb = new THREE.Vector3(...b); const m = new THREE.Mesh(new THREE.CylinderGeometry(r, r, va.distanceTo(vb), 6, 1, true), mat);
      m.position.copy(va).lerp(vb, 0.5).add(new THREE.Vector3(0, cy, 0)); m.quaternion.setFromUnitVectors(new THREE.Vector3(0, 1, 0), vb.clone().sub(va).normalize()); g.add(m); }
    this.scene.add(g); return g;
  }
  radial(inner = 0.45, outer = 0.28) {
    const cv = document.createElement('canvas'); cv.width = cv.height = 128; const g = cv.getContext('2d'); const gr = g.createRadialGradient(64, 64, 0, 64, 64, 64);
    gr.addColorStop(0, 'rgba(255,255,255,1)'); gr.addColorStop(inner * 0.4, 'rgba(255,255,255,.55)'); gr.addColorStop(inner, `rgba(255,255,255,${outer})`); gr.addColorStop(1, 'rgba(255,255,255,0)'); g.fillStyle = gr; g.fillRect(0, 0, 128, 128);
    return new THREE.CanvasTexture(cv);
  }

  // ---- the fixed machine
  build() {
    const s = this.scene;
    this.grid = new THREE.GridHelper(120, 120, C.faint, C.faint); this.grid.material.transparent = true; this.grid.material.opacity = 0.13; s.add(this.grid);
    this.poolMat = new THREE.MeshBasicMaterial({ map: this.radial(0.45, 0.28), color: hdr(C.amber, 0.2), transparent: true, blending: THREE.AdditiveBlending, depthWrite: false, toneMapped: false });
    const pool = new THREE.Mesh(new THREE.PlaneGeometry(26, 20), this.poolMat); pool.rotation.x = -Math.PI / 2; pool.position.y = 0.01; s.add(pool);
    this.box(PW * 2, PH, PD * 2, this.solid('#121110'), 0, 0, 0);
    this.platEdges = this.edges(new THREE.BoxGeometry(PW * 2, PH, PD * 2), C.dim, 0.32); this.platEdges.position.y = PH / 2; s.add(this.platEdges);
    this.box(PW * 2 - 0.5, 0.04, (EZ - 0.25) - (-PD + 0.25), this.solid('#1a1916'), 0, PH - 0.015, (EZ - 0.25 + -PD + 0.25) / 2);
    this.box(PW * 2 - 0.5, 0.02, (PD - 0.25) - (EZ + 0.25), this.solid('#0f0e0d'), 0, PH - 0.015, (PD - 0.25 + EZ + 0.25) / 2);
    this.nameMachine = this.paint('openswarm', 0.27, new THREE.Vector3(-PW + 0.3, PH / 2, PD + 0.004), FRONT, { anchor: 'l', color: C.ink, weight: 500 });
    this.names = [this.paint('host · trusted', 0.22, new THREE.Vector3(-PW + 0.45, PH + 0.03, -1.62), FLAT, { anchor: 'l' }),
      this.paint('agents · untrusted guests · one VM each', 0.24, new THREE.Vector3(-PW + 0.45, PH + 0.03, PD - 0.13), FLAT, { anchor: 'l' }),
      this.paint('edge · one vsock per agent', 0.16, new THREE.Vector3(-PW + 0.45, PH + 0.6, EZ + 0.03), FRONT, { anchor: 'l' })];
    // the volume: glowing tubes while it holds charge; ink lines once the run has the energy; dashed when the feed is lost
    const vg = new THREE.BoxGeometry(PW * 2, VH, PD * 2);
    this.volGlowMat = this.glowMat(C.amber, 1.8); this.volGlow = this.tubeEdges(PW * 2, VH, PD * 2, PH + VH / 2, this.compact ? 0.045 : 0.022, this.volGlowMat);
    this.volLine = this.edges(vg, C.faint, 0.55); this.volLine.position.y = PH + VH / 2; s.add(this.volLine);
    this.volDash = new THREE.LineSegments(new THREE.EdgesGeometry(vg), new THREE.LineDashedMaterial({ color: C.faint, dashSize: 0.25, gapSize: 0.25, transparent: true, opacity: 0 }));
    this.volDash.position.y = PH + VH / 2; this.volDash.computeLineDistances(); s.add(this.volDash);
    // the sealed case: frosted faces, a strap, the seal on the lid
    this.caseMat = new THREE.MeshStandardMaterial({ color: '#d9d2c4', transparent: true, opacity: 0, roughness: 0.4, depthWrite: false, side: THREE.DoubleSide });
    const cs = new THREE.Mesh(vg, this.caseMat); cs.position.y = PH + VH / 2; s.add(cs);
    this.strap = new THREE.Group(); for (const y of [PH + VH * 0.5, PH + VH * 0.5 + 0.18]) { const b = this.edges(new THREE.BoxGeometry(PW * 2 + 0.02, 0.0001, PD * 2 + 0.02), C.ink, 0.55); b.position.y = y; this.strap.add(b); } s.add(this.strap);
    this.sealRings = new THREE.Group(); for (const [r0, r1] of [[1.2, 1.26], [1.0, 1.02]]) { const m = new THREE.Mesh(new THREE.RingGeometry(r0, r1, 96), new THREE.MeshBasicMaterial({ color: C.ink, side: THREE.DoubleSide, transparent: true })); m.rotation.x = -Math.PI / 2; m.position.set(0, PH + VH + 0.01, 0); this.sealRings.add(m); } s.add(this.sealRings);
    this.sealWord = this.paint('sealed', 0.32, new THREE.Vector3(0, PH + VH + 0.02, -0.12), FLAT, { color: C.ink, weight: 500 });
    this.sealHash = this.paint(' ', 0.2, new THREE.Vector3(0, PH + VH + 0.02, 0.32), FLAT, { color: C.dim });
    // the edge wall and its doorways
    // it exists only while a run is here: an awaiting machine is an empty box (the edge is started for the run)
    this.wallGlass = this.box(PW * 2 - 0.5, 0.75, 0.05, new THREE.MeshStandardMaterial({ color: '#d8d0c0', transparent: true, opacity: 0.06, roughness: 0.2, depthWrite: false }), 0, PH, EZ);
    const we = this.edges(new THREE.BoxGeometry(PW * 2 - 0.5, 0.75, 0.05), C.dim, 0.45); we.position.set(0, PH + 0.375, EZ); s.add(we); this.wallEdge = we;
    this.doorMat = this.glowMat(C.amber, 1.3, 0); this.doorsDark = this.solid('#0c0b0a');
    this.doors = new THREE.Group(); s.add(this.doors);
    // services: risen by scale, named on their faces
    this.svc = {};
    for (const [n, x] of SERV) {
      const g = new THREE.Group(); g.position.set(x, PH, SZ); s.add(g);
      const geo = new THREE.BoxGeometry(1.3, 1.6, 1.3); geo.translate(0, 0.8, 0);
      const mesh = new THREE.Mesh(geo, this.solid('#1d1c19')); mesh.userData.hit = { station: n }; g.add(mesh); this.pickables.push(mesh);
      const e = this.edges(geo, C.ink, 0.22); g.add(e);
      const dash = new THREE.LineSegments(new THREE.EdgesGeometry(geo), new THREE.LineDashedMaterial({ color: hdr(C.amber, 1.6), dashSize: 0.12, gapSize: 0.1, transparent: true, opacity: 0, toneMapped: false })); dash.computeLineDistances(); g.add(dash);
      const cap = new THREE.Mesh(new THREE.PlaneGeometry(1.2, 1.2), this.glowMat(C.amber, 1.5, 0)); cap.rotation.x = -Math.PI / 2; cap.position.y = 1.603; g.add(cap);
      const name = this.paint(n, 0.24, new THREE.Vector3(x, PH + 1.3, SZ + 0.652), FRONT);
      this.svc[n] = { g, mesh, e, dash, cap, name, rise: 0, x };
    }
    this.ring = new THREE.Mesh(new THREE.RingGeometry(1.55, 1.6, 96), this.glowMat(C.amber, 1.5, 0)); this.ring.rotation.x = -Math.PI / 2; this.ring.position.set(0, PH + 0.03, SZ); s.add(this.ring);
    // the model provider: outside the machine, behind it and to the right
    this.prov = new THREE.Group(); this.prov.position.copy(this.provPos()); s.add(this.prov);
    this.provPlinth = this.box(4.6, 0.9, 1.6, this.solid('#141311'), 0, -2.2, 0, this.prov);
    const pe = this.edges(new THREE.BoxGeometry(4.6, 0.9, 1.6), C.dim, 0.3); pe.position.y = -1.75; this.prov.add(pe);
    this.provGem = new THREE.Mesh(new THREE.OctahedronGeometry(0.55), this.solid('#1d1c19', { emissive: new THREE.Color(C.amber), emissiveIntensity: 0 })); this.prov.add(this.provGem);
    this.provName = this.paint(' ', 0.42, new THREE.Vector3(0, -1.57, 0.804), FRONT, { color: C.ink, weight: 500, track: 0.12 }); this.prov.attach(this.provName);
    this.provSub = this.paint(' ', 0.19, new THREE.Vector3(0, -2.0, 0.804), FRONT); this.prov.attach(this.provSub);
    this.provName.position.set(0, -1.57, 0.804); this.provSub.position.set(0, -2.0, 0.804);
    // the charge: motes suspended in the volume while waiting; they collapse into the core when a run arrives
    const N = 420, rnd = seeded(7); this.moteHome = new Float32Array(N * 3); const pos = new Float32Array(N * 3), col = new Float32Array(N * 3);
    for (let i = 0; i < N; i++) { this.moteHome.set([(rnd() * 2 - 1) * (PW - 0.4), PH + 0.4 + rnd() * (VH - 0.7), (rnd() * 2 - 1) * (PD - 0.4)], i * 3); const c = hdr(rnd() < 0.15 ? C.hot : C.amber, 0.6 + rnd() * 2.6); col.set([c.r, c.g, c.b], i * 3); }
    pos.set(this.moteHome); this.moteSeed = Array.from({ length: N }, () => rnd() * 6.28);
    const mg = new THREE.BufferGeometry(); mg.setAttribute('position', new THREE.BufferAttribute(pos, 3)); mg.setAttribute('color', new THREE.BufferAttribute(col, 3));
    this.motes = new THREE.Points(mg, new THREE.PointsMaterial({ size: 3.2 * Math.min(2, devicePixelRatio), map: this.radial(0.3, 0.2), alphaTest: 0.01, vertexColors: true, transparent: true, depthWrite: false, toneMapped: false, sizeAttenuation: false, blending: THREE.AdditiveBlending })); s.add(this.motes);
    this.CORE = new THREE.Vector3(0, PH + 2.6, 0.6);
    this.halo = this.radial(0.18, 0.12);
    this.coreDot = new THREE.Mesh(new THREE.SphereGeometry(0.25, 24, 16), this.glowMat(C.hot, 12)); this.coreDot.position.copy(this.CORE); s.add(this.coreDot);
    this.coreHalo = new THREE.Sprite(new THREE.SpriteMaterial({ map: this.halo, color: hdr(C.amber, 1.4), transparent: true, depthWrite: false, blending: THREE.AdditiveBlending, toneMapped: false })); this.coreHalo.position.copy(this.CORE); s.add(this.coreHalo);
    // the seal sweep: a plane of light crossing the volume while the witness replays
    this.sweep = new THREE.Mesh(new THREE.PlaneGeometry(PW * 2, VH), new THREE.MeshBasicMaterial({ color: hdr(C.amber, 0.5), transparent: true, opacity: 0, side: THREE.DoubleSide, depthWrite: false, blending: THREE.AdditiveBlending, toneMapped: false }));
    this.sweep.position.set(0, PH + VH / 2, 0); s.add(this.sweep);
    this.layout(50);
  }
  provPos() { return this.compact ? new THREE.Vector3(1.2, 3.6, -12.5) : new THREE.Vector3(4.5, 3.2, -12.5); }

  // the agent slots: a 10-wide grid sized to the run (50 while waiting: the capacity the machine is built for)
  layout(n) {
    for (const sl of this.slots) { this.scene.remove(sl.g); }
    this.doors.clear(); this.slots = []; this.pickables = this.pickables.filter((p) => !p.userData.hit.agent);
    const cols = 10, rows = Math.max(1, Math.ceil(n / cols)), zSpan = (PD - 0.55) - (EZ + 0.9), dz = rows > 1 ? Math.min(0.82, zSpan / (rows - 1)) : 0, size = Math.min(0.5, dz ? dz * 0.62 : 0.5);
    this.cols = []; for (let c = 0; c < cols; c++) this.cols.push(-4.5 + c);
    for (const x of this.cols) { const d = this.box(0.22, 0.3, 0.07, this.doorsDark, x, PH, EZ, this.doors); d.userData.x = x; }
    this.doorGlow = this.cols.map((x) => { const d = this.box(0.22, 0.3, 0.075, this.doorMat, x, PH, EZ, this.doors); return d; });
    for (let i = 0; i < n; i++) {
      const x = this.cols[i % cols], z = EZ + 0.9 + Math.floor(i / cols) * dz;
      const g = new THREE.Group(); g.position.set(x, PH, z); this.scene.add(g);
      const dot = new THREE.Mesh(new THREE.CircleGeometry(0.06, 16), new THREE.MeshBasicMaterial({ color: C.faint, transparent: true, opacity: 0.8 })); dot.rotation.x = -Math.PI / 2; dot.position.y = 0.02; g.add(dot);
      const geo = new THREE.BoxGeometry(size, 1, size); geo.translate(0, 0.5, 0);
      const mesh = new THREE.Mesh(geo, this.solid('#161512')); mesh.scale.y = 0.001; g.add(mesh);
      const e = new THREE.LineSegments(new THREE.EdgesGeometry(geo), new THREE.LineBasicMaterial({ color: C.dim, transparent: true, opacity: 0 })); e.scale.y = 0.001; g.add(e);
      const cap = new THREE.Mesh(new THREE.PlaneGeometry(size * 0.88, size * 0.88), this.glowMat(C.amber, 1.05, 0)); cap.rotation.x = -Math.PI / 2; g.add(cap);
      const pick = new THREE.Mesh(new THREE.BoxGeometry(size, 0.6, size), new THREE.MeshBasicMaterial({ visible: false })); pick.position.y = 0.3; g.add(pick);
      const sl = { g, dot, mesh, e, cap, pick, x, z, size, h: 0, k: 0, name: null }; this.slots.push(sl);
    }
    this.slotN = n;
  }

  // ---- what app.js gives us
  setCtx(c) { this.ctx = c; }
  setTimeScale(s) { this.ts = s || 1; }
  setFocusAgent(n) { this.focusName = n || null; }
  focus() { this.frame(); }     // the inspect card opened or closed: refit the camera around it
  unfocus() { this.frame(); }
  sync(fn) { this.muted++; try { fn(); } finally { this.muted--; } }
  mute(fn) { this.muted++; try { fn(); } finally { this.muted--; } }
  beat(fn) { fn(); }
  cur() { return null; }
  resetView() { this.frame(); }
  wave() { this.v.wave = 1; }
  slotOf(name) { const S = this.ctx && this.ctx.S; if (!S) return null; const i = S.order.indexOf(name); return i >= 0 ? this.slots[i] : null; }
  // a moment: an orb along a path; mine = following that agent
  fly(points, dur, o = {}) {
    if (this.muted || REDUCED || this.orbs.length > 160) return;
    const curve = new THREE.CatmullRomCurve3(points, false, 'centripetal');
    const sp = new THREE.Sprite(new THREE.SpriteMaterial({ map: this.halo, color: o.col || hdr(C.hot, 2.2), transparent: true, depthWrite: false, blending: THREE.AdditiveBlending, toneMapped: false }));
    sp.scale.setScalar(0.32 * (o.big || 1)); this.scene.add(sp);
    const d = new THREE.Mesh(new THREE.SphereGeometry(0.045 * (o.big || 1), 10, 8), this.glowMat(o.mine || o.ink ? C.ink : C.hot, o.mine ? 9 : o.ink ? 2.5 : 4)); this.scene.add(d);
    // events reach the viewer in batches (the mirror syncs every ~2 s), so orbs that arrive in the same frame would fly
    // stacked and add up into one big blob. Each new orb waits a little behind the last one launched.
    const ts = Number.isFinite(this.ts) && this.ts > 0 ? this.ts : 1, D = dur / Math.min(4, Math.max(1, ts));
    if (!points.every((p) => p && Number.isFinite(p.x) && Number.isFinite(p.y) && Number.isFinite(p.z)) || !(D > 0)) { this.scene.remove(sp, d); return; }
    const now = performance.now() / 1000, gap = 0.06; this.nextLaunch = Math.max(now, this.nextLaunch || 0) + gap; const wait = Math.min(1.8, this.nextLaunch - now);
    sp.visible = false; d.visible = false;
    this.orbs.push({ curve, sp, d, t: -wait / D, dur: D });
  }
  orbStyle(name) { const mine = this.focusName && name === this.focusName; const other = this.focusName && !mine; return { mine, col: mine ? hdr(C.ink, 3.2) : other ? hdr(C.amber, 0.7) : null, big: mine ? 1.25 : 1 }; }
  act(name) { const sl = this.slotOf(name); if (!sl) return; const S = this.ctx.S; const a = S.agents[name]; if (a) a.lastAct = performance.now();
    const V = THREE.Vector3; this.fly([new V(sl.x, PH + 0.6, sl.z), new V(sl.x, PH + 0.35, EZ + 0.12), new V(sl.x * 0.5, PH + 0.4, EZ - 0.9), new V(0, PH + 1.2, SZ + 0.7)], 1.1, this.orbStyle(name));
    // the world accepts it and the witness records it (witness/inputs.jsonl, the input it replays at the seal): a small
    // ink mote, world -> witness, at most four a second so a busy run reads as a steady trickle, not a flood
    const now = performance.now(); if (now - (this.lastRec || 0) < 250) return; this.lastRec = now;
    const W = this.svc.witness ? this.svc.witness.x : -3.2;
    setTimeout(() => this.fly([new V(0.5, PH + 1.0, SZ), new V(W * 0.5, PH + 2.1, SZ + 0.2), new V(W + 0.4, PH + 1.3, SZ + 0.5)], 0.9, { big: 0.55, ink: true, col: hdr(C.ink, 1.6) }), 1100 / Math.min(4, Math.max(1, this.ts))); }
  message(name) { this.act(name); }
  call(name, ok) { const sl = this.slotOf(name); if (!sl) return; const V = THREE.Vector3, P = this.prov.position;
    this.fly([new V(sl.x, PH + 0.6, sl.z), new V(sl.x, PH + 0.35, EZ + 0.12), new V((sl.x + GX) / 2, PH + 0.4, EZ - 0.9), new V(GX, PH + 1.7, SZ), new V(GX + 0.4, PH + VH + 0.6, -PD), new V(P.x, P.y + 0.6, P.z + 2.2), new V(P.x, P.y, P.z + 0.5)], 2.2, { ...this.orbStyle(name), col: ok === false ? hdr(C.fault, 2) : this.orbStyle(name).col }); }

  // ---- picking
  pick(e) {
    const r = this.renderer.domElement.getBoundingClientRect();
    this.ray.setFromCamera(new THREE.Vector2((e.clientX - r.left) / r.width * 2 - 1, -(e.clientY - r.top) / r.height * 2 + 1), this.camera);
    const S = this.ctx && this.ctx.S; const targets = [...this.pickables, ...this.slots.filter((s) => s.name).map((s) => { s.pick.userData.hit = { agent: s.name }; return s.pick; })];
    const h = this.ray.intersectObjects(targets, false)[0]; if (!h) return null;
    const hit = h.object.userData.hit; if (hit.station && !(S && S.run)) return null; return hit;
  }

  // ---- the camera: a long lens at three-quarters, fitted into the free rect the panels leave
  freeRect(w, h) {
    const r = (sel) => { const el = document.querySelector(sel); if (!el || el.offsetParent === null || !el.innerHTML.trim()) return null; const b = el.getBoundingClientRect(); return b.height ? b : null; };
    const top = Math.max(r('#status')?.bottom ?? 0, r('#controls')?.bottom ?? 0) + 16;
    const bot = [r('#tl'), r('#panel')].filter(Boolean).map((b) => b.top); if (document.body.classList.contains('archive') && w < 640) bot.push(h * 0.38);
    const bottom = (bot.length ? Math.min(...bot) : h) - 16;
    const cs = getComputedStyle(document.documentElement), px = (v) => { const el = document.createElement('div'); el.style.width = v; document.body.appendChild(el); const n = el.getBoundingClientRect().width; el.remove(); return n; };
    const sheet = document.body.classList.contains('archive') && w >= 640 ? px(cs.getPropertyValue('--sheet')) + px(cs.getPropertyValue('--gut')) + 24 : 0;
    const side = sheet || (document.body.classList.contains('details') ? Math.min(380, w) : 0);
    const right = w - side - 16;
    const ce = document.getElementById('card'), card = w >= 640 && ce && !ce.classList.contains('hidden') ? ce.getBoundingClientRect() : null, left = card ? card.right + 16 : 16;   // an open inspect card pushes the scene right, as details does from the other side
    return { left: Math.min(left, right - 200), right: Math.max(right, 200), top, bottom: Math.max(bottom, top + h * 0.3) };
  }
  frame() {
    const w = innerWidth, h = innerHeight; if (!w || !h) return; this.compact = w < 640;
    this.renderer.setSize(w, h); this.composer.setSize(w, h); this.bloom.resolution.set(Math.min(w, 960), Math.min(h, 960));
    const cam = this.camera; cam.aspect = w / h; cam.fov = h > w ? 26 : 22;
    const R = this.freeRect(w, h), rw = R.right - R.left, rh = R.bottom - R.top;
    const B = []; for (const x of [-PW, PW]) for (const y of [0, PH + VH]) for (const z of [-PD, PD]) B.push(new THREE.Vector3(x, y, z));
    if (this.v.provider > 0.05) { const P = this.prov.position; for (const dx of [-2.3, 2.3]) B.push(P.clone().add(new THREE.Vector3(dx, -2.2, 0.8)), P.clone().add(new THREE.Vector3(dx, 0.6, -0.8))); }
    const prev = this.fitKey && this.fitKey.w === w && this.fitKey.h === h ? this.fitKey.Rs : null;
    this.fitKey = { R, B, w, h, Rs: prev ? { ...prev } : { ...R } };
    this.place(0);
  }
  place(drift) {
    const K = this.fitKey || {}; if (!K.R) return; const { B, w, h } = K, cam = this.camera;
    const now = performance.now(), dt = Math.min(0.05, (now - (this.glideAt || now)) / 1000); this.glideAt = now;
    const a = REDUCED ? 1 : 1 - Math.exp(-dt * 7.5);   // ~0.4 s to settle, no overshoot
    for (const k of ['left', 'right', 'top', 'bottom']) K.Rs[k] += (K.R[k] - K.Rs[k]) * a;
    const R = K.Rs, rw = R.right - R.left, rh = R.bottom - R.top;
    const target = new THREE.Vector3(0.6, 1.4, 0.2), az = THREE.MathUtils.degToRad(42 + drift), el = THREE.MathUtils.degToRad(31);
    const dir = new THREE.Vector3(Math.cos(el) * Math.sin(az), Math.sin(el), Math.cos(el) * Math.cos(az));
    const bbox = (d) => { cam.clearViewOffset(); cam.position.copy(target).addScaledVector(dir, d); cam.lookAt(target); cam.updateProjectionMatrix(); cam.updateMatrixWorld();
      let x0 = 1e9, x1 = -1e9, y0 = 1e9, y1 = -1e9; for (const p of B) { const v = p.clone().project(cam); const x = (v.x + 1) / 2 * w, y = (1 - v.y) / 2 * h; x0 = Math.min(x0, x); x1 = Math.max(x1, x); y0 = Math.min(y0, y); y1 = Math.max(y1, y); } return { x0, x1, y0, y1 }; };
    let d = this.fitD || 50; for (let k = 0; k < 3; k++) { const b = bbox(d); d *= Math.max((b.x1 - b.x0) / (rw * 0.8), (b.y1 - b.y0) / (rh * 0.8)); }   // the machine takes 80 % of the free rect: room to breathe
    const sheet = document.body.classList.contains('archive');
    if (!sheet) this.liveD = d; else if (this.liveD) d = Math.max(d, this.liveD);
    this.fitD = d; const b = bbox(d);
    this.scene.fog.near = d * 0.8; this.scene.fog.far = d * 1.9; cam.far = d * 4;
    cam.setViewOffset(w, h, (b.x0 + b.x1) / 2 - (R.left + R.right) / 2, (b.y0 + b.y1) / 2 - (R.top + R.bottom) / 2, w, h); cam.updateProjectionMatrix();
  }

  // ---- every frame: ease the scene toward the state
  tick(dt) {
    this.t += dt; const c = this.ctx, S = c && c.S, st = (c && c.stage) || 'awaiting', v = this.v, now = performance.now();
    const run = !!(c && c.hasRun) && !['awaiting', 'nosignal', 'archive', 'loading'].includes(st);
    // slots follow the run's agents (50 while waiting)
    const n = run ? Math.max(1, S.order.length) : 50; if (n !== this.slotN) this.layout(n);
    // the charge
    const readyFrac = run && S.order.length ? S.order.filter((x) => { const a = S.agents[x]; return a && (a.state === 'ready' || a.state === 'playing' || a.state === 'done'); }).length / S.order.length : 0;
    const T = { glow: { awaiting: 1.8, loading: 1.5, preparing: 1.6, services: 1.25, agents: 0.9 * (1 - readyFrac) + 0.1 }[st] ?? 0, dash: st === 'nosignal' ? 0.45 : 0,
      ink: st === 'sealed' || st === 'failed' ? 0.95 : 0.55, pool: { awaiting: 1, loading: 1, preparing: 1, services: 0.6, agents: 0.3 + 0.3 * (1 - readyFrac), playing: 0.22, sealing: 0.1 }[st] ?? 0,
      collapse: ['loading', 'preparing', 'services', 'agents'].includes(st) ? 1 : 0, core: { loading: 0.9, preparing: 1, services: 0.6, agents: 0.35 * (1 - readyFrac) + 0.05 }[st] ?? 0,
      sealed: st === 'sealed' || st === 'failed' ? 1 : 0, sweep: st === 'sealing' ? 1 : 0, names: run ? 1 : 0, provider: run && ['agents', 'playing', 'sealing', 'sealed', 'failed'].includes(st) ? 1 : 0,
      provLit: st === 'playing' ? 1 : 0, doors: st === 'agents' || st === 'playing' ? 1 : 0, ring: st === 'playing' ? 1 : 0 };
    const rate = REDUCED ? 60 : 2.2;
    for (const k of Object.keys(T)) v[k] = ease(v[k], T[k], dt, k === 'collapse' ? 1.6 : rate);
    v.wave = Math.max(0, v.wave - dt * 1.4);
    // heartbeat: the volume brightens a little with the feed (a live event in the last second)
    const beat = st === 'awaiting' && c && c.lastLiveAt && Date.now() - c.lastLiveAt < 1200 ? 0.25 : 0;
    this.volGlowMat.color.copy(hdr(C.amber, Math.max(0.01, v.glow + beat))); this.volGlowMat.opacity = Math.min(1, v.glow / 0.6); this.volGlow.visible = v.glow > 0.02;
    this.volLine.material.color.set(v.sealed > 0.5 ? C.ink : C.faint); this.volLine.material.opacity = v.ink * (1 - v.dash * 2);
    this.volDash.material.opacity = v.dash;
    this.poolMat.color.copy(hdr(C.amber, 0.2 * v.pool)); this.rim.intensity = 0.12 + 0.25 * v.pool;
    this.grid.material.opacity = st === 'nosignal' ? 0.07 : 0.13;
    this.caseMat.opacity = 0.07 * v.sealed; this.strap.visible = v.sealed > 0.02; this.strap.children.forEach((b) => { b.material.opacity = 0.55 * v.sealed; });
    this.sealRings.children.forEach((m) => { m.material.opacity = v.sealed; m.visible = v.sealed > 0.02; });
    this.sealWord.material.opacity = v.sealed; this.sealWord.visible = v.sealed > 0.02;
    if (S && S.sealed) this.sealHash.repaint(String(S.sealed.digest || S.sealed.commit || '').replace('sha256:', '').slice(0, 8) || ' ');
    this.sealHash.material.opacity = v.sealed; this.sealHash.visible = v.sealed > 0.02;
    if (st === 'failed') this.sealWord.repaint('failed'); else this.sealWord.repaint('sealed');
    // names: the machine always; the tiers and the edge once a run is here
    if (this.where === undefined) { this.where = null; fetch('/api/where', { cache: 'no-store' }).then((r) => r.json()).then((w) => { this.where = w; }).catch(() => {}); }
    const w = this.where, live = !this.ctx || this.ctx.mode !== 'replay', mname = live && w && w.kind === 'ssh' ? w.ip : (S && S.host && (S.host.name || S.host.host)) || (live && w && w.name);
    this.nameMachine.repaint(mname || 'openswarm');
    for (const m of this.names) { m.material.opacity = v.names; m.visible = v.names > 0.02; }
    // the edge wall and its doorways rise with the run's names and are gone while the machine waits
    const wv = v.names, wOn = wv > 0.02;
    if (this.wallGlass) { this.wallGlass.material.opacity = 0.06 * wv; this.wallGlass.visible = wOn; this.wallGlass.scale.y = Math.max(0.001, wv); this.wallGlass.position.y = PH + 0.375 * wv; }
    if (this.wallEdge) { this.wallEdge.material.opacity = 0.45 * wv; this.wallEdge.visible = wOn; this.wallEdge.scale.y = Math.max(0.001, wv); this.wallEdge.position.y = PH + 0.375 * wv; }
    this.doors.visible = wOn; this.doors.scale.y = Math.max(0.001, wv);
    // motes and the core
    const pos = this.motes.geometry.attributes.position.array, H = this.moteHome, k = v.collapse, cr = this.CORE;
    // the charge rises: each mote is born on the floor, drifts up at its own speed and wanders a little, fades out near
    // the top of the volume and is born again below. A constant, slow flow (the waiting screen's motion).
    const col = this.motes.geometry.attributes.color.array, base = this.moteBase || (this.moteBase = Float32Array.from(col));
    const y0 = PH + 0.15, span = VH - 0.5;
    for (let i = 0; i < pos.length / 3; i++) { const sd = this.moteSeed[i], drift = REDUCED ? 0 : 0.18;
      const speed = 0.12 + (sd / 6.28) * 0.28, ph = (H[i * 3 + 1] - y0) / span;   // the home height seeds where in its climb it starts
      const f = REDUCED ? ph : (ph + this.t * speed / span) % 1;                    // 0 = on the floor, 1 = at the top
      const hx = H[i * 3] + Math.sin(this.t * 0.35 + sd) * drift, hy = y0 + f * span, hz = H[i * 3 + 2] + Math.cos(this.t * 0.31 + sd) * drift;
      const fade = Math.min(1, f / 0.12) * Math.min(1, (1 - f) / 0.25);
      for (let c = 0; c < 3; c++) col[i * 3 + c] = base[i * 3 + c] * fade;
      const kk = Math.min(1, k * (1 + (sd / 6.28) * 0.6));
      pos[i * 3] = hx + (cr.x - hx) * kk; pos[i * 3 + 1] = hy + (cr.y - hy) * kk; pos[i * 3 + 2] = hz + (cr.z - hz) * kk; }
    this.motes.geometry.attributes.position.needsUpdate = true; this.motes.geometry.attributes.color.needsUpdate = true;
    const moteVis = st === 'nosignal' ? 0.15 : run ? Math.max(0, 1 - k) * 0.9 + (k < 0.95 ? 0.1 : 0) : 1; this.motes.material.opacity = moteVis; this.motes.visible = moteVis > 0.02 && (run ? T.collapse > 0 || k > 0.05 : true);
    const coreS = Math.max(0, v.core * Math.min(1, k * 1.2)), pulse = 1 + (REDUCED ? 0 : Math.sin(this.t * 2.4) * 0.04);
    this.coreDot.scale.setScalar(Math.max(0.001, coreS * pulse)); this.coreDot.visible = coreS > 0.01;
    this.coreHalo.scale.setScalar(Math.max(0.001, (0.9 + 1.6 * coreS) * coreS)); this.coreHalo.visible = coreS > 0.01;
    // services
    for (const [nm] of SERV) {
      const o = this.svc[nm], m = S ? serviceMode(S, nm, st) : 'none';
      o.rise = ease(o.rise, m === 'none' || m === 'forming' ? 0 : 1, dt, rate);
      o.mesh.scale.y = Math.max(0.001, o.rise); o.e.scale.y = Math.max(0.001, o.rise); o.mesh.visible = o.rise > 0.01; o.e.visible = o.rise > 0.01;
      o.e.material.color.set(m === 'down' ? C.fault : m === 'lit' ? C.amber : C.ink); o.e.material.opacity = m === 'done' ? 0.12 : m === 'down' ? 0.9 : 0.22;
      o.mesh.material.color.set(m === 'done' ? '#141311' : '#1d1c19');
      o.dash.material.opacity = ease(o.dash.material.opacity, m === 'forming' ? 0.8 : 0, dt, rate); o.dash.visible = o.dash.material.opacity > 0.02;
      o.cap.material.opacity = ease(o.cap.material.opacity, m === 'lit' ? 1 : 0, dt, rate); o.cap.position.y = 1.603 * o.rise; o.cap.visible = o.cap.material.opacity > 0.02;
      o.name.material.opacity = o.rise; o.name.visible = o.rise > 0.05; o.name.repaint(nm); o.name.material.color.set(m === 'done' ? C.faint : '#ffffff');
    }
    this.ring.material.opacity = 0.75 * v.ring + 0.6 * v.wave; this.ring.scale.setScalar(1 + v.wave * 0.25); this.ring.visible = this.ring.material.opacity > 0.02;
    // the provider: name from the models the gateway serves; a mock gateway has no outside provider
    const gw = S && S.gateway, models = (gw && gw.models) || [], mock = gw && /mock/i.test(String(gw.mode || '') + models.join(' '));
    const m0 = String(models[0] || ''), prov = mock ? 'mock model' : /claude|anthropic/i.test(m0) ? 'anthropic' : /gpt|openai|^o\d/i.test(m0) ? 'openai' : /gemini|google/i.test(m0) ? 'google' : m0 ? m0.split(/[/:]/)[0] : 'model provider';
    this.provName.repaint(prov); this.provSub.repaint(mock ? 'inside the gateway · no outside calls' : 'model provider' + (m0 ? ' · ' + m0 : ''));
    const pv = v.provider; this.prov.visible = pv > 0.02; this.prov.traverse((o) => { if (o.material && 'opacity' in o.material && o !== this.prov) { o.material.transparent = true; o.material.opacity = pv; } });
    this.provGem.material.emissiveIntensity = 0.6 * v.provLit; this.provGem.rotation.y += dt * 0.3 * v.provLit;
    // doors
    this.doorMat.opacity = v.doors;
    // agents
    const fx = this.focusName;
    for (let i = 0; i < this.slots.length; i++) {
      const sl = this.slots[i], name = run ? S.order[i] : null; sl.name = name || null;
      const md = name ? agentMode(S, name, now) : 'dot';
      const tgtH = md === 'dot' ? 0 : md === 'boot' ? 0.26 : sl.size;
      sl.h = ease(sl.h, tgtH, dt, rate * 1.5);
      sl.mesh.scale.y = Math.max(0.001, sl.h); sl.e.scale.y = Math.max(0.001, sl.h); sl.mesh.visible = sl.h > 0.01 && md !== 'boot'; sl.cap.position.y = sl.h + 0.003;
      sl.e.material.opacity = md === 'boot' ? 0.7 : md === 'failed' ? 0.95 : md === 'done' ? 0.12 : sl.h > 0.01 ? 0.25 : 0;
      sl.e.material.color.set(md === 'failed' ? C.fault : md === 'done' || md === 'boot' ? (md === 'boot' ? C.dim : C.ink) : C.hot);
      sl.mesh.material.color.set(md === 'done' || md === 'failed' ? '#1a1917' : '#161512');
      const mine = fx && name === fx, capK = md === 'act' ? (fx && !mine ? 0.8 : 1.45) : md === 'ready' ? (fx && !mine ? 0.55 : 1.05) : 0;
      sl.k = ease(sl.k, mine && (md === 'ready' || md === 'act') ? 2.4 : capK, dt, 8);
      sl.cap.material.color.copy(mine ? hdr(C.ink, sl.k) : hdr(md === 'act' && !fx ? C.hot : C.amber, Math.max(0.01, sl.k))); sl.cap.material.opacity = Math.min(1, sl.k * 2); sl.cap.visible = sl.k > 0.02;
      sl.dot.visible = md === 'dot'; sl.dot.material.color.set(st === 'awaiting' ? C.amber : C.faint); sl.dot.material.opacity = st === 'nosignal' ? 0.3 : st === 'awaiting' ? 0.9 : name ? 0.8 : 0.35;
    }
    // the seal sweep
    this.sweep.material.opacity = 0.08 * v.sweep; this.sweep.visible = v.sweep > 0.02; this.sweep.position.z = -PD + ((this.t * 0.35) % 1) * PD * 2;
    // orbs
    for (let i = this.orbs.length - 1; i >= 0; i--) { const o = this.orbs[i]; o.t += dt / o.dur; if (o.t >= 1) { this.scene.remove(o.sp, o.d); o.sp.material.dispose(); o.d.geometry.dispose(); o.d.material.dispose(); this.orbs.splice(i, 1); continue; }
      if (!Number.isFinite(o.t) || o.t >= 1) { this.scene.remove(o.sp, o.d); this.orbs.splice(i, 1); continue; }   // a bad orb never takes the frame down
      if (o.t < 0) continue; o.sp.visible = true; o.d.visible = true;
      const p = o.curve.getPoint(o.t); o.sp.position.copy(p); o.d.position.copy(p); const a = Math.min(1, o.t * 6, (1 - o.t) * 6); o.sp.material.opacity = a; o.d.material.opacity = a; }
    // camera: refit when the provider appears; a slow drift
    if ((this.v.provider > 0.05) !== this.provInFit) { this.provInFit = this.v.provider > 0.05; this.frame(); }
    const cls = document.body.className; if (cls !== this.fitCls) { this.fitCls = cls; this.fitAt = 0; }
    if (!this.fitAt || now - this.fitAt > 250) { this.fitAt = now; const R = this.freeRect(innerWidth, innerHeight), K = this.fitKey && this.fitKey.R; if (K && (Math.abs(R.top - K.top) > 4 || Math.abs(R.bottom - K.bottom) > 4 || Math.abs(R.left - K.left) > 4 || Math.abs(R.right - K.right) > 4)) this.frame(); }
    this.place(REDUCED ? 0 : Math.sin(this.t * 2 * Math.PI / 96) * 3);
    this.composer.render();
  }
}
