// nostage.js: the stage for the text page. app.js drives a stage through the same calls either way; this one draws
// nothing, loads nothing (no three.js), and only keeps the few contracts app.js relies on: sync/mute/beat run their
// function, cur() is null, the hook slots (onPick, onSort, onStation) can be assigned, every other call is a no-op.
export class Stage {
  constructor() {
    this.machines = new Map(); this.models = new Map(); this.queue = []; this.tweens = []; this.camTween = null; this.touched = false; this.phaseView = 'home';
    this.onPick = null; this.onSort = null; this.onStation = null; this.focusAgent = null;
    return new Proxy(this, { get: (t, k) => (k in t ? t[k] : () => {}) });
  }
  sync(fn) { fn(); }
  mute(fn) { fn(); }
  beat(fn) { fn(); }
  cur() { return null; }
  setFocusAgent(name) { this.focusAgent = name || null; }
  focus() {} unfocus() {}
}
