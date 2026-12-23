/* Queue, Plans, Map, model router and Lisp pages. The server decides everything; this file draws
 * what it returns and sends the owner's taps. Text from notes, models or tasks is only ever put in
 * with textContent. Intent follows Jade Vault's docs; code and drawings are NautiK9's own. */
(function () {
  'use strict';
  const $ = id => document.getElementById(id);
  function el(tag, attrs, ...kids) {
    const e = tag === 'svg' || SVG.has(tag) ? document.createElementNS('http://www.w3.org/2000/svg', tag) : document.createElement(tag);
    for (const k in attrs || {}) {
      const v = attrs[k];
      if (v == null || v === false) continue;
      if (k.startsWith('on')) e.addEventListener(k.slice(2), v);
      else if (k === 'value' || k === 'checked') e[k] = v;
      else e.setAttribute(k, v === true ? '' : v);
    }
    kids.flat().forEach(c => c != null && c !== false && e.append(c));
    return e;
  }
  const SVG = new Set(['g', 'rect', 'line', 'path', 'text', 'polygon', 'title']);
  async function api(url, body) {
    const r = await fetch(url, body === undefined ? {} : { method: 'POST', headers: { 'Content-Type': 'application/json' }, body: JSON.stringify(body) });
    let v = null;
    try { v = await r.json(); } catch (e) { /* not JSON */ }
    if (!r.ok || !v) throw new Error((v && v.error) || 'HTTP ' + r.status);
    return v;
  }
  /** Run a tap's action; what goes wrong is shown in `box`. */
  async function act(box, fn) {
    $(box).textContent = '';
    try { return await fn(); } catch (e) { $(box).textContent = String(e && e.message || e); }
  }
  const btn = (label, fn, cls) => el('button', { type: 'button', class: cls, onclick: fn }, label);
  const active = id => { const p = $('pane-' + id); return p && p.classList.contains('active') && !document.hidden; };
  function goTab(id) {
    const b = [...document.querySelectorAll('.tab-btn')].find(b => (b.getAttribute('onclick') || '').includes("'" + id + "'"));
    if (b) { switchTab(id, b); b.scrollIntoView({ inline: 'center', block: 'nearest' }); }
  }
  const when = t => t ? new Date(t * 1000).toLocaleString([], { weekday: 'short', hour: '2-digit', minute: '2-digit', day: 'numeric', month: 'short' }) : '';

  // ── Queue ────────────────────────────────────────────────────────────────
  const TIER = { 1: 'Now', 2: 'Next', 3: 'Goals' };
  let q = null;
  function badge() { $('jpQBadge').textContent = q && q.waiting ? q.waiting : ''; }
  const qDo = (url, body) => act('jpQErr', async () => { q = await api(url, body); drawQ(); });
  function task(t) {
    const go = a => () => (a !== 'cancel' || confirm('Cancel "' + t.title + '"?')) && qDo('/api/queue/tasks/' + t.id, { action: a });
    const ended = ['done', 'failed', 'cancelled'].includes(t.state);
    const facts = [t.kind, t.by === 'mack' ? 'added by Mack' : null, q.running === t.id ? 'working now' : t.state, t.start_at && t.start_at > q.now ? 'starts ' + when(t.start_at) : null, t.due ? 'due ' + when(t.due) : null, t.steps ? t.steps + ' model calls' : null];
    return el('div', { class: 'jp-task', 'data-state': t.state, 'data-task': t.id },
      el('b', {}, t.title),
      el('div', { class: 'jp-sub' }, facts.filter(Boolean).join(' · ')),
      t.note && el('div', { class: 'jp-sub' }, t.note),
      t.needs.length > 0 && el('div', { class: 'jp-row' }, el('span', {}, 'Mack asks to use: ' + t.needs.join(', ')), btn('Allow', go('allow'), 'jp-on'), btn('Deny', go('deny'), 'jp-warn')),
      !ended && el('div', { class: 'jp-row' },
        t.tier > 1 && btn('Do next', go('next')),
        t.state === 'ready' ? btn('Pause', go('pause')) : t.needs.length === 0 && btn('Resume', go('resume')),
        btn('Done', go('done')), btn('Cancel', go('cancel'), 'jp-warn')));
  }
  function drawQ() {
    badge();
    const s = q.settings;
    $('jpQOn').className = s.on ? 'jp-on' : '';
    $('jpQOn').textContent = s.on ? 'Mack works on his own: ON' : 'Mack works on his own: OFF';
    $('jpQOn').setAttribute('aria-pressed', s.on);
    $('jpQStop').style.display = q.running ? '' : 'none';
    $('jpQStatus').textContent = q.status + ' · model calls left: ' + q.left_hour + ' this hour, ' + q.left_day + ' today';
    const live = q.tasks.filter(t => !['done', 'failed', 'cancelled'].includes(t.state)), old = q.tasks.filter(t => !live.includes(t));
    $('jpQList').replaceChildren(...[1, 2, 3].flatMap(n => {
      const l = live.filter(t => t.tier === n);
      return l.length ? [el('h4', {}, TIER[n]), ...l.map(task)] : [];
    }), live.length ? '' : el('p', { class: 'jp-sub' }, 'The queue is empty.'));
    $('jpQOld').replaceChildren(...old.slice(-15).reverse().map(task), old.length ? '' : el('p', { class: 'jp-sub' }, 'Nothing yet.'));
    $('jpQHist').replaceChildren(...q.history.slice(-20).reverse().map(h => el('div', { class: 'jp-sub' }, when(h.at) + ' · ' + h.title + ' · ' + h.steps + ' calls · ' + h.result)), q.history.length ? '' : el('p', { class: 'jp-sub' }, 'Nothing yet.'));
    if (!$('jpQSet').contains(document.activeElement)) {
      for (const i of $('jpQSet').querySelectorAll('[data-k]')) i.type === 'checkbox' ? i.checked = s[i.dataset.k] : i.value = s[i.dataset.k];
    }
  }
  const loadQ = () => qDo('/api/queue');
  function buildQ() {
    const num = (k, label) => el('label', {}, label, el('input', { type: 'number', min: 0, 'data-k': k }));
    const time = (k, label) => el('label', {}, label, el('input', { type: 'time', 'data-k': k }));
    const chk = (k, label) => el('label', {}, el('input', { type: 'checkbox', 'data-k': k }), label);
    const kind = el('select', { id: 'jpQKind', 'aria-label': 'Kind' }, [['prompt', 'Do once'], ['goal', 'Goal (keeps working on it)'], ['playbook', 'Playbook (name)'], ['flow', 'Flow (name)'], ['lisp', 'Lisp (code)']].map(([v, l]) => el('option', { value: v }, l)));
    $('pane-queue').append(
      el('div', { class: 'card jp' }, el('div', { class: 'card-header' }, el('span', { class: 'card-title' }, '⏳ Queue')),
        el('div', { class: 'jp-row' }, el('button', { type: 'button', id: 'jpQOn', onclick: () => qDo('/api/queue/settings', { on: !q.settings.on }) }, '...'), el('button', { type: 'button', id: 'jpQStop', class: 'jp-warn', onclick: () => qDo('/api/queue/stop', {}) }, 'Stop')),
        el('p', { class: 'jp-sub', id: 'jpQStatus' }), el('p', { class: 'jp-err', id: 'jpQErr', role: 'alert' }), el('div', { id: 'jpQList' })),
      el('div', { class: 'card jp' }, el('div', { class: 'card-header' }, el('span', { class: 'card-title' }, 'Add a task')),
        el('textarea', { id: 'jpQText', placeholder: 'What should Mack do?', 'aria-label': 'Task' }),
        el('div', { class: 'jp-row' }, kind, el('label', {}, 'Start', el('input', { type: 'datetime-local', id: 'jpQAt' })),
          btn('Add', () => act('jpQErr', async () => {
            const b = { text: $('jpQText').value, kind: kind.value };
            if ($('jpQAt').value) b.at = $('jpQAt').value;
            q = await api('/api/queue/tasks', b);
            $('jpQText').value = $('jpQAt').value = '';
            drawQ();
          }), 'jp-on'))),
      el('div', { class: 'card jp' }, el('details', { id: 'jpQSet' }, el('summary', {}, 'Limits'),
        el('div', { class: 'jp-row' }, num('steps_hour', 'Model calls an hour'), num('steps_day', 'Model calls a day')),
        el('div', { class: 'jp-row' }, time('quiet_from', 'Quiet from'), time('quiet_to', 'until')),
        el('div', { class: 'jp-row' }, num('pause_active_secs', 'Wait after you were active (seconds)'), num('rr_every', 'Every Nth turn goes to a goal')),
        el('div', { class: 'jp-row' }, chk('work_on_plans', 'Work on his tasks in Plans'), chk('local_model', 'Also use the model on the phone (battery)')),
        btn('Save', () => {
          const b = {};
          for (const i of $('jpQSet').querySelectorAll('[data-k]')) b[i.dataset.k] = i.type === 'checkbox' ? i.checked : i.type === 'number' ? Number(i.value) : i.value;
          document.activeElement && document.activeElement.blur();
          qDo('/api/queue/settings', b);
        }, 'jp-btn'))),
      el('div', { class: 'card jp' }, el('details', {}, el('summary', {}, 'What he did'), el('div', { id: 'jpQHist' })), el('details', {}, el('summary', {}, 'Ended tasks'), el('div', { id: 'jpQOld' }))));
  }

  // ── Plans ────────────────────────────────────────────────────────────────
  let plan = null, scale = 'days';
  const PX = { days: 34, weeks: 12, months: 4 }, DAY = 86400000, RH = 40, NAME = 118;
  const D = s => Date.parse(s + 'T00:00:00Z'), iso = ms => new Date(ms).toISOString().slice(0, 10);
  const COLOR = { done: 'var(--emerald)', late: 'var(--rose)', mine: 'var(--marine)', mack: 'var(--brass)' };
  async function loadPlans(pick) {
    await act('jpPErr', async () => {
      const names = (await api('/api/plans')).plans, sel = $('jpPSel');
      const want = pick || sel.value || names[0];
      sel.replaceChildren(...names.map(n => el('option', { value: n }, n)));
      $('jpPTools').style.display = names.length ? '' : 'none';
      if (!names.length) { plan = null; $('jpPChart').replaceChildren(el('p', { class: 'jp-sub', style: 'padding:12px' }, 'No plan yet. Make one, or ask Mack to.')); return; }
      sel.value = names.includes(want) ? want : names[0];
      plan = await api('/api/plans/' + encodeURIComponent(sel.value));
      drawP(true);
    });
  }
  const pDo = body => act('jpPErr', async () => { plan = await api('/api/plans/' + encodeURIComponent(plan.name), body); drawP(); $('jpPSaid').textContent = plan.said || ''; return true; });
  function drawP(jump) {
    const box = $('jpPChart'), T = plan.tasks, px = PX[scale];
    if (!T.length) { box.replaceChildren(el('p', { class: 'jp-sub', style: 'padding:12px' }, 'Empty plan. Add a task.')); return; }
    const today = D(plan.today);
    const from = Math.min(today, ...T.map(t => D(t.start))) - 2 * DAY, to = Math.max(today, ...T.map(t => D(t.end))) + 7 * DAY;
    const n = Math.min(Math.round((to - from) / DAY), 4000), X = ms => NAME + (ms - from) / DAY * px, H = 34 + T.length * RH;
    const s = el('svg', { width: NAME + n * px, height: H, role: 'img', 'aria-label': 'Chart of ' + plan.title });
    for (let i = 0; i < n; i++) {
      const d = new Date(from + i * DAY), first = d.getUTCDate() === 1, mon = d.getUTCDay() === 1;
      if (scale === 'days' || (scale === 'weeks' && mon) || first) {
        s.append(el('line', { x1: X(+d), x2: X(+d), y1: 22, y2: H, stroke: 'var(--border)', 'stroke-width': first ? 2 : 1 }));
        s.append(el('text', { x: X(+d) + 3, y: 16, 'font-size': 11, fill: 'var(--text-sub)' }, scale === 'days' && i === 1 && !first ? '' : first || i === 0 ? d.toLocaleDateString([], { month: 'short', day: 'numeric', timeZone: 'UTC' }) : scale === 'months' ? '' : String(d.getUTCDate())));
      }
    }
    const row = id => T.findIndex(t => t.id === id), Y = i => 30 + i * RH;
    T.forEach((t, i) => t.deps.forEach(d => {
      const j = row(d);
      if (j < 0) return;
      const x1 = X(D(T[j].end)), y1 = Y(j) + 13, x2 = X(D(t.start)), y2 = Y(i) + 13;
      s.append(el('path', { d: `M${x1} ${y1} h6 V${y2 - (y2 > y1 ? 13 : -13)} H${x2 - 6} V${y2} h6`, fill: 'none', stroke: t.critical && T[j].critical ? 'var(--rose)' : 'var(--text-sub)', 'stroke-width': 1.5 }));
      s.append(el('polygon', { points: `${x2},${y2} ${x2 - 6},${y2 - 4} ${x2 - 6},${y2 + 4}`, fill: 'var(--text-sub)' }));
    }));
    s.append(el('line', { x1: X(today), x2: X(today), y1: 20, y2: H, stroke: 'var(--accent)', 'stroke-width': 2, 'stroke-dasharray': '5 4' }));
    T.forEach((t, i) => {
      const x = X(D(t.start)), w = Math.max((D(t.end) - D(t.start)) / DAY * px, 8), y = Y(i);
      const c = t.percent >= 100 ? COLOR.done : t.state === 'late' ? COLOR.late : t.owner === 'mack' ? COLOR.mack : COLOR.mine;
      const g = el('g', { class: 'jp-bar', 'data-task': t.id, tabindex: 0, role: 'button', 'aria-label': `${t.name}, ${t.start}, ${t.percent} percent` }, el('title', {}, `${t.name}: ${t.start}, ${t.days} days, ${t.percent} %`));
      if (t.milestone) g.append(el('polygon', { points: `${x},${y + 1} ${x + 12},${y + 13} ${x},${y + 25} ${x - 12},${y + 13}`, fill: c }));
      else g.append(el('rect', { x, y, width: w, height: 26, rx: 5, fill: c, opacity: 0.45, stroke: t.critical ? 'var(--rose)' : 'none', 'stroke-width': 2 }), el('rect', { x, y, width: w * t.percent / 100, height: 26, rx: 5, fill: c }));
      drag(g, t, px);
      g.addEventListener('keydown', e => { if (e.key === 'Enter' || e.key === ' ') { e.preventDefault(); edit(t); } });
      s.append(g);
    });
    // The names stay at the left edge while the chart scrolls.
    const names = el('g', {});
    names.append(el('rect', { x: 0, y: 0, width: NAME - 4, height: H, fill: 'var(--surface-card)' }));
    T.forEach((t, i) => { const c = [...t.name]; names.append(el('text', { x: 6, y: Y(i) + 17, 'font-size': 12.5, fill: 'var(--text-main)' }, c.length > 16 ? c.slice(0, 15).join('') + '…' : t.name)); });
    s.append(names);
    const keep = box.scrollLeft, top = box.scrollTop;
    box.replaceChildren(s);
    box.scrollLeft = jump ? Math.max(0, X(today) - NAME - 60) : keep; box.scrollTop = top;
    box.onscroll = () => names.setAttribute('transform', `translate(${box.scrollLeft} 0)`);
    box.onscroll();
  }
  /** Drag moves a bar by whole days; a tap opens it. */
  function drag(g, t, px) {
    let x0 = null, days = 0;
    g.addEventListener('pointerdown', e => { x0 = e.clientX; days = 0; g.setPointerCapture(e.pointerId); });
    g.addEventListener('pointermove', e => { if (x0 === null) return; days = Math.round((e.clientX - x0) / px); if (Math.abs(e.clientX - x0) < 6) days = 0; g.setAttribute('transform', `translate(${days * px} 0)`); });
    g.addEventListener('pointercancel', () => { x0 = null; g.removeAttribute('transform'); });
    g.addEventListener('pointerup', async () => {
      if (x0 === null) return;
      x0 = null;
      if (!days) return edit(t);
      if (!await pDo({ op: 'move', id: t.id, start: iso(D(t.start) + days * DAY) })) g.removeAttribute('transform');
    });
  }
  function edit(t) {
    const f = $('jpPEdit'), isNew = !t;
    t = t || { name: '', start: '', days: 1, owner: 'me', percent: 0, milestone: false, deps: [], notes: '' };
    const inp = (k, a) => el('input', Object.assign({ 'data-f': k, value: t[k] }, a));
    const deps = plan.tasks.filter(o => o.id !== t.id).map(o => el('label', {}, el('input', { type: 'checkbox', 'data-d': o.id, checked: t.deps.includes(o.id) }), o.name));
    const owner = el('select', { 'data-f': 'owner' }, el('option', { value: 'me' }, 'Me'), el('option', { value: 'mack' }, 'Mack'));
    owner.value = t.owner;
    const ms = el('input', { type: 'checkbox', 'data-f': 'milestone', checked: t.milestone });
    f.replaceChildren(el('div', { class: 'card-header' }, el('span', { class: 'card-title' }, isNew ? 'New task' : t.name)),
      el('div', { class: 'jp-row' }, inp('name', { placeholder: 'Name', 'aria-label': 'Name' })),
      el('div', { class: 'jp-row' }, el('label', {}, 'Start', inp('start', { type: 'date' })), el('label', {}, 'Days', inp('days', { type: 'number', min: 0, max: 3660 }))),
      el('div', { class: 'jp-row' }, el('label', {}, 'Who', owner), el('label', {}, 'Done %', inp('percent', { type: 'number', min: 0, max: 100 })), el('label', {}, ms, 'Milestone')),
      deps.length ? el('details', { open: t.deps.length > 0 }, el('summary', {}, 'Waits for'), el('div', { class: 'jp-row' }, deps)) : '',
      el('textarea', { 'data-f': 'notes', placeholder: 'Notes', 'aria-label': 'Notes', value: t.notes }),
      el('div', { class: 'jp-row' },
        btn('Save', async () => {
          const b = { op: isNew ? 'add' : 'update', deps: [...f.querySelectorAll('[data-d]')].filter(i => i.checked).map(i => i.dataset.d) };
          if (!isNew) b.id = t.id;
          for (const i of f.querySelectorAll('[data-f]')) b[i.dataset.f] = i.type === 'checkbox' ? i.checked : i.type === 'number' ? Number(i.value) : i.value;
          if (!b.start) delete b.start;
          if (await pDo(b)) f.style.display = 'none';
        }, 'jp-on'), btn('Close', () => { f.style.display = 'none'; }),
        !isNew && btn('Remove', async () => { if (confirm('Remove "' + t.name + '"?') && await pDo({ op: 'remove', id: t.id })) f.style.display = 'none'; }, 'jp-warn')));
    f.style.display = '';
    f.scrollIntoView({ block: 'nearest', behavior: 'smooth' });
  }
  function buildP() {
    const zoom = ['days', 'weeks', 'months'].map(z => btn(z[0].toUpperCase() + z.slice(1), e => { scale = z; zoom.forEach(b => b.className = ''); e.currentTarget.className = 'jp-on'; if (plan) drawP(true); }, z === scale ? 'jp-on' : ''));
    $('pane-plans').append(el('div', { class: 'card jp' }, el('div', { class: 'card-header' }, el('span', { class: 'card-title' }, '📅 Plans')),
      el('div', { class: 'jp-row' }, el('select', { id: 'jpPSel', 'aria-label': 'Plan', onchange: () => loadPlans() }), btn('New plan', () => {
        const n = prompt('Name of the plan');
        if (n && n.trim()) act('jpPErr', async () => { await api('/api/plans', { name: n.trim() }); await loadPlans(n.trim()); });
      })),
      el('div', { class: 'jp-row', id: 'jpPTools' }, btn('Add a task', () => plan && edit(null), 'jp-on'), btn('Tidy up', () => plan && pDo({ op: 'plan' })), zoom),
      el('p', { class: 'jp-err', id: 'jpPErr', role: 'alert' }), el('div', { class: 'jp-scroll', id: 'jpPChart' }), el('p', { class: 'jp-sub', id: 'jpPSaid' }),
      el('p', { class: 'jp-sub' }, 'Drag a bar to move it, tap it to edit. Blue is yours, amber is Mack\'s, green is done, red is late. A red edge is the longest chain.')),
    el('div', { class: 'card jp', id: 'jpPEdit', style: 'display:none' }));
  }

  // ── Map ──────────────────────────────────────────────────────────────────
  const CELL = 32;
  let cam = [0, 0, 1, 1]; // the part of the room that is drawn: x, y, columns, rows
  let map = null, pos = null, steps = [], seen = null, bubble = '', bubbleT = 0, face = null, raf = 0, walkT = 0, stick = null;
  const TINT = { vault: '#d97706', agents: '#8b5cf6', tools: '#64748b', bench: '#b45309', archive: '#475569', stacks: '#0d9488', fleet: '#0284c7', comms: '#db2777', deck: '#16a34a', lockers: '#7c3aed', gate: '#38bdf8' };
  const ICON = { vault: '🗝️', agents: '🐕', tools: '🔧', bench: '🪚', archive: '🗄️', stacks: '📚', fleet: '⚓', comms: '✉️', deck: '📅', lockers: '🧰', gate: '🌊' };
  const lcDo = body => act('lcErr', async () => { take(await api('/api/loci', body)); return true; });
  function take(m) {
    const first = !map;
    map = m;
    if (first) { pos = [m.x, m.y]; seen = { walk: m.walk, said: m.said, opened: m.opened }; }
    else {
      if (m.walk !== seen.walk) { if (m.path.length) steps = m.path.slice(); else if (!steps.length && !stick) pos = [m.x, m.y]; }
      if (m.said !== seen.said) { bubble = m.say; bubbleT = performance.now() + 6000; }
      if (m.opened !== seen.opened) m.open ? show(m.open) : $('lcPlace').style.display = 'none';
      seen = { walk: m.walk, said: m.said, opened: m.opened };
    }
    kick();
  }
  const wall = (x, y) => !map.room[y] || map.room[y][x] === undefined || map.room[y][x] === '#';
  const desk = (x, y) => map.places.find(p => p.x === x && p.y === y);
  const free = (x, y) => !wall(x, y) && !desk(x, y);
  function kick() { if (!raf && active('map')) raf = requestAnimationFrame(frame); }
  function frame(t) {
    raf = 0;
    if (!map || !active('map')) return;
    if (t - walkT > 110) {
      walkT = t;
      if (stick) {
        const n = [pos[0] + stick[0], pos[1] + stick[1]];
        if (free(...n)) pos = n;
      } else if (steps.length) pos = steps.shift();
    }
    draw(t);
    if (steps.length || stick || bubbleT > t) raf = requestAnimationFrame(frame);
  }
  function draw(t) {
    const c = $('lcCanvas'), W = map.room[0].length, H = map.room.length, g = c.getContext('2d');
    // A narrow screen shows the part around Mack, so that names stay readable.
    const cw = c.clientWidth < 600 ? 14 : W, ch = c.clientWidth < 600 ? 13 : H, mid = (v, n, all) => Math.max(0, Math.min(Math.round(v - n / 2 + 0.5), all - n));
    cam = [mid(pos[0], cw, W), mid(pos[1], ch, H), cw, ch];
    if (c.width !== cw * CELL || c.height !== ch * CELL) { c.width = cw * CELL; c.height = ch * CELL; }
    const L = cam[0] * CELL, T = cam[1] * CELL, RGT = L + c.width;
    g.setTransform(1, 0, 0, 1, -L, -T);
    for (let y = 0; y < H; y++) for (let x = 0; x < W; x++) {
      // planks on the floor, stone for the walls
      if (wall(x, y)) { g.fillStyle = '#1e293b'; g.fillRect(x * CELL, y * CELL, CELL, CELL); g.fillStyle = '#334155'; g.fillRect(x * CELL + 1, y * CELL + 1, CELL - 2, CELL / 2 - 2); }
      else { g.fillStyle = (x + y * 3) % 5 < 2 ? '#6b4a2f' : '#75523a'; g.fillRect(x * CELL, y * CELL, CELL, CELL); g.fillStyle = 'rgba(0,0,0,0.18)'; g.fillRect(x * CELL, y * CELL + CELL - 2, CELL, 2); }
    }
    g.textAlign = 'center';
    for (const p of map.places) {
      const x = p.x * CELL, y = p.y * CELL;
      g.fillStyle = 'rgba(0,0,0,0.35)'; g.fillRect(x - 3, y + 5, CELL + 6, CELL);
      g.fillStyle = TINT[p.id]; g.fillRect(x - 4, y - 2, CELL + 8, CELL + 2);
      g.font = '22px sans-serif'; g.fillStyle = '#fff'; g.fillText(ICON[p.id], x + CELL / 2, y + 23);
      g.font = 'bold 15px sans-serif';
      const label = p.name + (p.memories ? ' (' + p.memories + ')' : ''), w = g.measureText(label).width + 10, cx = Math.min(Math.max(x + CELL / 2, w / 2), W * CELL - w / 2), ly = p.y < H - 3 ? y + CELL + 5 : y - 26;
      g.fillStyle = 'rgba(2,6,23,0.75)'; g.fillRect(cx - w / 2, ly, w, 21); g.fillStyle = '#f8fafc'; g.fillText(label, cx, ly + 16);
    }
    const mx = pos[0] * CELL + CELL / 2, my = pos[1] * CELL + CELL / 2, r = 21;
    if (map.light !== 'lit') {
      const l = g.createRadialGradient(mx, my, 30, mx, my, map.light === 'dim' ? 330 : 150);
      l.addColorStop(0, 'rgba(2,6,23,0)'); l.addColorStop(1, map.light === 'dim' ? 'rgba(2,6,23,0.72)' : 'rgba(2,6,23,0.97)');
      g.fillStyle = l; g.fillRect(L, T, c.width, c.height);
    }
    g.save(); g.beginPath(); g.arc(mx, my, r, 0, 7); g.fillStyle = '#b45309'; g.fill(); g.clip();
    if (face && face.complete && face.naturalWidth) { const k = Math.min(face.naturalWidth, face.naturalHeight); g.drawImage(face, (face.naturalWidth - k) / 2, 0, k, k, mx - r, my - r, 2 * r, 2 * r); }
    g.restore(); g.lineWidth = 3; g.strokeStyle = '#fbbf24'; g.beginPath(); g.arc(mx, my, r, 0, 7); g.stroke();
    if (bubble && bubbleT > t) {
      g.font = '17px sans-serif';
      const lines = []; let ln = '';
      for (const w of bubble.split(/\s+/)) { if (ln && g.measureText(ln + ' ' + w).width > 300) { lines.push(ln); ln = w; } else ln = ln ? ln + ' ' + w : w; }
      lines.push(ln);
      const w = Math.min(Math.max(...lines.map(l => g.measureText(l).width)) + 20, c.width), h = lines.length * 21 + 14, bx = Math.min(Math.max(mx, L + w / 2 + 4), RGT - w / 2 - 4), by = my - r - h - 8 > T ? my - r - h - 8 : my + r + 8;
      g.fillStyle = '#f8fafc'; g.fillRect(bx - w / 2, by, w, h); g.fillStyle = '#0f172a'; lines.forEach((l, i) => g.fillText(l, bx, by + 23 + i * 21));
    }
  }
  function show(id) {
    act('lcErr', async () => {
      const p = await api('/api/loci/' + id), box = $('lcPlace');
      const say = $('lcNew') && $('lcNew').value;
      box.replaceChildren(el('div', { class: 'card-header' }, el('span', { class: 'card-title' }, ICON[id] + ' ' + p.name), btn('Close', () => lcDo({ action: 'close' }), 'jp-btn')),
        el('p', { class: 'jp-sub' }, p.about), el('div', { class: 'jp-row' }, p.tabs.map(t => { const b = [...document.querySelectorAll('.tab-btn')].find(b => (b.getAttribute('onclick') || '').includes("'" + t + "'")); return b && btn(b.textContent.trim(), () => goTab(t)); })),
        el('h4', {}, 'Pinned here'), ...(p.memories || []).map(m => el('div', { class: 'jp-row', 'data-mem': m.id }, el('span', { style: 'flex:1 1 60%' }, m.text, el('div', { class: 'jp-sub' }, (m.by === 'mack' ? 'Mack' : 'You') + ', ' + m.at)), btn('Remove', async () => { if (await lcDo({ action: 'forget', id: m.id })) show(id); }))),
        (p.memories || []).length ? '' : el('p', { class: 'jp-sub' }, 'Nothing yet.'),
        el('div', { class: 'jp-row' }, el('input', { id: 'lcNew', maxlength: 240, placeholder: 'Pin something here', 'aria-label': 'Pin something here', value: say || '' }), btn('Pin', async () => { const t = $('lcNew').value.trim(); if (t && await lcDo({ action: 'remember', place: id, text: t })) { $('lcNew').value = ''; show(id); } }, 'jp-on')),
        p.items.length ? el('h4', {}, 'Kept here') : '', ...p.items.map(i => el('div', { style: 'margin:6px 0' }, i.text, el('div', { class: 'jp-sub' }, i.sub))));
      box.style.display = '';
      box.scrollIntoView({ block: 'nearest', behavior: 'smooth' });
    });
  }
  /** The owner's own steps: sent when they stop, and they end a walk of Mack's. */
  function hold(d) { if (map) { steps = []; stick = d; kick(); } }
  function release() { if (stick) { stick = null; lcDo({ action: 'at', x: pos[0], y: pos[1] }); } }
  function tap(e) {
    if (!map) return;
    const r = $('lcCanvas').getBoundingClientRect();
    const x = cam[0] + Math.floor((e.clientX - r.left) / r.width * cam[2]), y = cam[1] + Math.floor((e.clientY - r.top) / r.height * cam[3]);
    const near = map.places.map(p => [Math.max(Math.abs(p.x - x), Math.abs(p.y - y)), p]).sort((a, b) => a[0] - b[0])[0];
    if (near[0] <= 1) lcDo({ action: 'open', place: near[1].id });
    else if (free(x, y)) lcDo({ action: 'goto', x, y });
  }
  function buildM() {
    face = new Image(); face.onload = kick;
    // Fetched, because the picture needs the token that only fetch sends.
    fetch('/assets/mack.jpg').then(r => r.ok && r.blob()).then(b => { if (b) face.src = URL.createObjectURL(b); }).catch(() => {});
    const pad = (l, name, d) => { const b = el('button', { type: 'button', 'aria-label': name }, l); b.addEventListener('pointerdown', e => { e.preventDefault(); hold(d); }); ['pointerup', 'pointerleave', 'pointercancel'].forEach(n => b.addEventListener(n, release)); return b; };
    $('pane-map').append(el('div', { class: 'card jp' }, el('div', { class: 'card-header' }, el('span', { class: 'card-title' }, '🗺️ Vault map')),
      el('div', { id: 'lcWrap' }, el('canvas', { id: 'lcCanvas', tabindex: 0, role: 'application', 'aria-label': 'Vault map: tap a place, or walk with the arrow keys', onclick: tap })),
      el('div', { class: 'jp-row' }, pad('◀', 'West', [-1, 0]), pad('▲', 'North', [0, -1]), pad('▼', 'South', [0, 1]), pad('▶', 'East', [1, 0]), btn('💡', () => lcDo({ action: 'light', preset: { lit: 'dim', dim: 'black', black: 'lit' }[map.light] })), el('select', { id: 'lcGo', 'aria-label': 'Go to', onchange: e => { if (e.target.value) lcDo({ action: 'open', place: e.target.value }); e.target.value = ''; } })),
      el('p', { class: 'jp-err', id: 'lcErr', role: 'alert' })), el('div', { class: 'card jp', id: 'lcPlace', style: 'display:none' }));
    const K = { ArrowLeft: [-1, 0], ArrowRight: [1, 0], ArrowUp: [0, -1], ArrowDown: [0, 1] };
    $('lcCanvas').addEventListener('keydown', e => { if (K[e.key]) { e.preventDefault(); hold(K[e.key]); } });
    $('lcCanvas').addEventListener('keyup', e => K[e.key] && release());
    $('lcCanvas').addEventListener('blur', release);
  }
  const loadM = () => act('lcErr', async () => {
    take(await api('/api/loci'));
    if ($('lcGo').options.length < 2) $('lcGo').replaceChildren(el('option', { value: '' }, 'Go to...'), ...map.places.map(p => el('option', { value: p.id }, p.name)));
  });

  // ── Model router (Settings) and Lisp (Automations) ───────────────────────
  let rt = null;
  function choice(c) {
    const sel = el('select', { 'data-c': 'provider', 'aria-label': 'Provider' }, rt.providers.map(p => el('option', { value: p.name }, p.name)));
    if (c.provider) sel.value = c.provider;
    const row = el('div', { class: 'jp-row', 'data-choice': true }, sel, el('input', { 'data-c': 'model', placeholder: 'model (blank = its own)', 'aria-label': 'Model', value: c.model || '' }), el('input', { 'data-c': 'good_at', placeholder: 'good at... (code, small talk)', 'aria-label': 'Good at', value: c.good_at || '' }), btn('✕', () => row.remove(), 'jp-warn'));
    return row;
  }
  const loadR = () => act('jpRErr', async () => {
    rt = await api('/api/router');
    const s = rt.settings;
    $('jpROn').checked = s.on; $('jpRThr').value = Math.round(s.threshold * 100);
    $('jpRList').replaceChildren(...(s.choices.length ? s.choices : [{}, {}]).map(choice));
    $('jpRDec').replaceChildren(el('option', { value: '' }, 'the usual first model'), ...rt.providers.map(p => el('option', { value: p.name }, p.name)));
    $('jpRDec').value = s.decider ? s.decider.provider : '';
    $('jpRNote').textContent = rt.picked_by_hand ? 'You picked ' + rt.picked_by_hand + ' by hand, so the router waits.' : '';
  });
  function readR() {
    const old = rt.settings.decider, d = $('jpRDec').value;
    return { on: $('jpROn').checked, threshold: Number($('jpRThr').value) / 100, timeout_secs: rt.settings.timeout_secs,
      decider: d ? (old && old.provider === d ? old : { provider: d, good_at: 'deciding' }) : null,
      choices: [...$('jpRList').querySelectorAll('[data-choice]')].map(r => { const g = k => r.querySelector(`[data-c=${k}]`).value.trim(); return { provider: g('provider'), model: g('model') || null, good_at: g('good_at') }; }).filter(c => c.good_at || c.model) };
  }
  function pickText(p) {
    const name = p.model || p.provider || '';
    return p.used ? `Router: ${name}, ${Math.round(p.confidence * 100)} % sure${p.method === 'self-reported' ? ' (its own guess)' : ''}` : `Router: usual model (${p.why})`;
  }
  window.n9RoutedText = p => p ? pickText(p) + '\n' : '';
  function buildR() {
    const last = $('rcCard');
    last.before(el('div', { class: 'card jp', id: 'jpRCard' }, el('div', { class: 'card-header' }, el('span', { class: 'card-title' }, '🧭 Model router')),
      el('p', { class: 'jp-sub' }, 'Before each chat message a quick decision picks the model that suits it. When it is not sure, or the pick fails, the usual model answers.'),
      el('div', { class: 'jp-row' }, el('label', {}, el('input', { type: 'checkbox', id: 'jpROn' }), 'On'), el('label', {}, 'At least % sure', el('input', { type: 'number', id: 'jpRThr', min: 0, max: 100 })), el('label', {}, 'Decided by', el('select', { id: 'jpRDec' }))),
      el('div', { id: 'jpRList' }), el('div', { class: 'jp-row' }, btn('Add a model', () => $('jpRList').append(choice({}))), btn('Save', () => act('jpRErr', async () => { await api('/api/router', readR()); await loadR(); $('jpRNote').textContent = 'Saved.'; }), 'jp-on')),
      el('div', { class: 'jp-row' }, el('input', { id: 'jpRMsg', placeholder: 'Try a message', 'aria-label': 'Try a message' }), btn('Try', () => act('jpRErr', async () => { $('jpRNote').textContent = 'Deciding...'; const p = await api('/api/router/test', { message: $('jpRMsg').value }).catch(e => { $('jpRNote').textContent = ''; throw e; }); $('jpRNote').textContent = pickText(p) + ' · ' + p.ms + ' ms'; }))),
      el('p', { class: 'jp-sub', id: 'jpRNote' }), el('p', { class: 'jp-err', id: 'jpRErr', role: 'alert' })));
  }
  function buildL() {
    $('pane-auto').append(el('div', { class: 'card jp' }, el('div', { class: 'card-header' }, el('span', { class: 'card-title' }, 'λ Jade Lisp')),
      el('textarea', { id: 'jpLCode', spellcheck: 'false', autocapitalize: 'off', style: 'font-family:monospace', 'aria-label': 'Program', value: '(->> (range 1 11) (map (fn (x) (* x x))) (reduce +))' }),
      el('div', { class: 'jp-row' }, el('label', {}, el('input', { type: 'checkbox', id: 'jpLPure' }), 'No tools or notes'), btn('Run', async () => {
        $('jpLOut').textContent = 'Running...';
        try {
          const r = await api('/api/agent/lisp', { code: $('jpLCode').value, pure: $('jpLPure').checked });
          $('jpLOut').textContent = r.output + (r.ok ? '=> ' + r.result : 'ERROR: ' + r.error) + '\n' + r.fuel_used + ' steps, ' + r.millis + ' ms';
        } catch (e) { $('jpLOut').textContent = 'ERROR: ' + e.message; }
      }, 'jp-on')), el('pre', { id: 'jpLOut' })));
  }

  buildQ(); buildP(); buildM(); buildR(); buildL();
  window.jpOpen = id => ({ queue: loadQ, plans: () => loadPlans(), map: loadM, settings: loadR }[id] || (() => {}))();
  // The open page follows what Mack does; the badge is refreshed once a minute.
  setInterval(() => { if (active('queue')) loadQ(); if (active('map') && !stick && !steps.length) loadM(); }, 4000);
  const peek = async () => { if (!document.hidden && !active('queue')) try { q = await api('/api/queue'); badge(); } catch (e) { /* shown when the tab opens */ } };
  setInterval(peek, 60000); setTimeout(peek, 3000);
})();
