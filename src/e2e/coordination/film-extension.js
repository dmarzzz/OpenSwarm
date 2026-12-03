/* Additional results use the existing film's table layout and typography. */
for (const [id, tags] of [
  ['rteams', ['G1', 'G2', 'G3', 'L1', 'M1', 'D1']],
  ['rsolo', ['W1', 'W2', 'W3']],
]) {
  const sc = scene(id), s0 = st(id), K = T[id];
  el('h', sc, esc(K.head));
  const xs = [730, 920, 1110, 1300, 1490, 1710], y0 = 330, rh = 76;
  NUM.followup.tasks.forEach((task, j) => {
    el('inst', sc, esc(task.label), `left:${xs[j]-95}px;top:${y0-65}px;width:190px;text-align:center;font-size:23px`);
  });
  el('inst', sc, 'Total /43', `left:${xs[5]-95}px;top:${y0-65}px;width:190px;text-align:center;font-size:23px`);
  tags.forEach((tag, i) => {
    const row = NUM.followup.rows.find(r => r.tag === tag), y = y0 + i * rh;
    appear(tx(sc, 100, y + 8, row.label, 30), s0 + .4 + i * .3);
    const total = row.scores.every(score => score !== null)
      ? row.scores.reduce((sum, score) => sum + score, 0) : null;
    [...row.scores, total].forEach((score, j) => {
      const n = el('nw', sc, score === null ? 'pending' : String(score),
        `left:${xs[j]-95}px;top:${y}px;width:190px;text-align:center;font-size:${score === null ? 24 : 42}px;color:var(--${score === null ? 'dim' : 'ink'});font-weight:700`);
      appear(n, s0 + .6 + i * .3 + j * .07);
    });
  });
  K.notes.forEach((line, i) => tx(sc, 100, 850 + i * 45, line, 26, 'var(--dim)'));
}

{
  const sc = scene('rroles'), s0 = st('rroles'), K = T.rroles;
  el('h', sc, esc(K.head));
  K.rows.forEach((row, i) => {
    appear(tx(sc, 100, 350 + i * 145, row[0], 36, i === 0 ? 'var(--amber)' : 'var(--ink)'), s0 + .5 + i * 2);
    appear(tx(sc, 100, 410 + i * 145, row[1], 28, 'var(--dim)'), s0 + 1 + i * 2);
  });
}
