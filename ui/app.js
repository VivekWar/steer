'use strict';
// steer dashboard. No framework: state in S, render functions write HTML,
// one delegated listener per pane. Server pushes "something changed" over
// SSE; we refetch only what changed (revision counters per project).

const $ = (sel, el = document) => el.querySelector(sel);
const $$ = (sel, el = document) => Array.from(el.querySelectorAll(sel));
const ESC = { '&': '&amp;', '<': '&lt;', '>': '&gt;', '"': '&quot;', "'": '&#39;' };
const esc = (s) => String(s ?? '').replace(/[&<>"']/g, (c) => ESC[c]);
const MOD = /Mac|iPhone|iPad/.test(navigator.platform) ? '⌘' : 'Ctrl';

const saved = {
  get(k, d) { try { const v = localStorage.getItem('steer.' + k); return v == null ? d : JSON.parse(v); } catch { return d; } },
  set(k, v) { try { localStorage.setItem('steer.' + k, JSON.stringify(v)); } catch { /* private mode */ } },
};

const S = {
  state: null,
  sel: saved.get('project', null),
  tab: 'inbox',
  drafts: {},
  inboxKey: null,
  activity: { dir: null, rev: -1, events: [] },
  decisions: { dir: null, rev: -1, records: [], filter: '' },
  files: { dir: null, rev: -1, list: [], described: 0, truncated: false },
  open: new Set(),
  selFile: null,
  fileView: null,
  expanded: new Set(),
  filter: '',
  touchedOnly: false,
  seen: null,
  alerts: saved.get('alerts', false),
  theme: saved.get('theme', 'system'),
};

async function api(path, body) {
  const opts = body === undefined ? {} : { method: 'POST', headers: { 'Content-Type': 'application/json' }, body: JSON.stringify(body) };
  const res = await fetch(path, opts);
  const json = await res.json().catch(() => ({}));
  if (!res.ok) throw new Error(json.error || res.statusText);
  return json;
}

// ------------------------------------------------------------ helpers

const pad = (n) => String(n).padStart(2, '0');
function hhmm(ms) { const d = new Date(ms); return `${pad(d.getHours())}:${pad(d.getMinutes())}`; }
function fullDate(ms) { return new Date(ms).toLocaleString(); }
function ago(ms) {
  const s = Math.max(0, (Date.now() - ms) / 1000);
  if (s < 60) return 'just now';
  if (s < 3600) return `${Math.floor(s / 60)} min ago`;
  if (s < 86400) return `${Math.floor(s / 3600)} h ago`;
  return new Date(ms).toLocaleDateString();
}
function shortDir(dir) { return dir.replace(/^\/(Users|home)\/[^/]+/, '~'); }

let toastTimer;
function toast(msg, onClick) {
  const t = $('#toast');
  t.textContent = msg;
  t.hidden = false;
  t.onclick = () => { t.hidden = true; if (onClick) onClick(); };
  clearTimeout(toastTimer);
  toastTimer = setTimeout(() => { t.hidden = true; }, onClick ? 7000 : 2600);
}

function current() { return S.state?.projects.find((p) => p.dir === S.sel) || null; }
function pendingFor(dir) { return (S.state?.requests || []).filter((r) => r.dir === dir); }

// Line diff via LCS; edits are small hunks, so O(n*m) is fine.
function diffLines(a, b) {
  const A = a === '' ? [] : a.split('\n');
  const B = b === '' ? [] : b.split('\n');
  const n = A.length, m = B.length;
  if (n * m > 300000) return [...A.map((l) => ['d', l]), ...B.map((l) => ['a', l])];
  const T = new Uint32Array((n + 1) * (m + 1));
  const w = m + 1;
  for (let i = n - 1; i >= 0; i--) {
    for (let j = m - 1; j >= 0; j--) {
      T[i * w + j] = A[i] === B[j] ? T[(i + 1) * w + j + 1] + 1 : Math.max(T[(i + 1) * w + j], T[i * w + j + 1]);
    }
  }
  const out = [];
  let i = 0, j = 0;
  while (i < n && j < m) {
    if (A[i] === B[j]) { out.push([' ', A[i]]); i++; j++; }
    else if (T[(i + 1) * w + j] >= T[i * w + j + 1]) out.push(['d', A[i++]]);
    else out.push(['a', B[j++]]);
  }
  while (i < n) out.push(['d', A[i++]]);
  while (j < m) out.push(['a', B[j++]]);
  return out;
}

function renderDiff(edits) {
  const rows = [];
  edits.forEach((e, k) => {
    if (k > 0) rows.push('<div class="sep">⋯</div>');
    for (const [t, line] of diffLines(e.old || '', e.new || '')) {
      rows.push(`<div class="${t === ' ' ? '' : t}">${esc(line) || ' '}</div>`);
    }
  });
  return `<div class="diff">${rows.join('')}</div>`;
}

// ------------------------------------------------------------ data flow

let refreshTimer = null;
function scheduleRefresh() {
  clearTimeout(refreshTimer);
  refreshTimer = setTimeout(refresh, 50);
}

async function refresh() {
  let st;
  try { st = await api('/api/state'); } catch { setConn(false); return; }
  setConn(true);
  const first = S.state === null;
  S.state = st;
  handleNewRequests(st.requests, first);
  if (!st.projects.some((p) => p.dir === S.sel)) selectProject(st.projects[0]?.dir || null, true);
  renderProjects();
  renderHead();
  renderInbox();
  loadTabData();
  loadFiles();
  const total = st.requests.length;
  document.title = total ? `(${total}) steer` : 'steer';
}

function handleNewRequests(requests, first) {
  const ids = new Set(requests.map((r) => r.id));
  if (S.seen === null || first) { S.seen = ids; return; }
  const fresh = requests.filter((r) => !S.seen.has(r.id));
  S.seen = ids;
  if (!fresh.length) return;
  const r = fresh[0];
  const p = S.state.projects.find((x) => x.dir === r.dir);
  const label = r.kind === 'decision' ? r.payload.question : `Plan: ${r.payload.goal}`;
  if (r.dir !== S.sel) {
    if (!pendingFor(S.sel).length) selectProject(r.dir);
    else toast(`${p?.name || 'Another project'} needs a decision. Open`, () => selectProject(r.dir));
  }
  if (S.tab !== 'inbox' && r.dir === S.sel) setTab('inbox');
  if (S.alerts && 'Notification' in window && Notification.permission === 'granted' && document.hidden) {
    const n = new Notification(`${p?.name || 'Claude'} needs you`, { body: label, tag: r.id });
    n.onclick = () => { window.focus(); selectProject(r.dir); setTab('inbox'); n.close(); };
  }
}

function loadTabData() {
  const p = current();
  if (!p) return;
  if (S.tab === 'activity' && (S.activity.dir !== p.dir || S.activity.rev !== p.revs.activity)) {
    const rev = p.revs.activity;
    api(`/api/activity?dir=${encodeURIComponent(p.dir)}`).then((d) => {
      S.activity = { dir: p.dir, rev, events: d.events };
      renderActivity();
    }).catch(() => {});
  }
  if (S.tab === 'decisions' && (S.decisions.dir !== p.dir || S.decisions.rev !== p.revs.decisions)) {
    const rev = p.revs.decisions;
    api(`/api/decisions?dir=${encodeURIComponent(p.dir)}`).then((d) => {
      S.decisions = { ...S.decisions, dir: p.dir, rev, records: d.records };
      renderDecisions();
    }).catch(() => {});
  }
}

function loadFiles() {
  const p = current();
  if (!p) { renderTree(); renderFileDetail(); return; }
  if (S.files.dir === p.dir && S.files.rev === p.revs.files) return;
  const rev = p.revs.files;
  api(`/api/files?dir=${encodeURIComponent(p.dir)}`).then((d) => {
    const changedDir = S.files.dir !== p.dir;
    S.files = { dir: p.dir, rev, list: d.files, described: d.described, truncated: d.truncated };
    renderTree();
    if (S.selFile && !changedDir) loadFile(S.selFile, true);
    else renderFileDetail();
  }).catch(() => {});
}

function selectProject(dir, quiet) {
  if (dir === S.sel && !quiet) return;
  S.sel = dir;
  saved.set('project', dir);
  S.inboxKey = null;
  S.selFile = null;
  S.fileView = null;
  S.open = new Set(saved.get('open:' + dir, []));
  if (!quiet) {
    renderProjects();
    renderHead();
    renderInbox();
    loadTabData();
    loadFiles();
  }
}

function setTab(tab) {
  S.tab = tab;
  $$('#tabs [role="tab"]').forEach((b) => b.setAttribute('aria-selected', String(b.dataset.tab === tab)));
  $$('[data-tab-body]').forEach((el) => { el.hidden = el.dataset.tabBody !== tab; });
  if (tab === 'activity') renderActivity();
  if (tab === 'decisions') renderDecisions();
  loadTabData();
}

let es = null;
function connect() {
  es = new EventSource('/api/events');
  es.onmessage = scheduleRefresh;
  es.onopen = () => { setConn(true); scheduleRefresh(); };
  es.onerror = () => setConn(false);
}

function setConn(on) {
  const c = $('#conn');
  c.className = 'conn ' + (on ? 'on' : 'off');
  c.title = on ? 'Connected to the steer server' : 'Server not reachable. It starts again when Claude Code needs it, or run: steer open';
}

// ------------------------------------------------------------ left pane

function renderProjects() {
  const list = S.state?.projects || [];
  const el = $('#projects');
  if (!list.length) {
    el.innerHTML = '<div class="empty-left">No projects yet. Start Claude Code in any folder with the steer plugin installed.</div>';
    return;
  }
  el.innerHTML = list.map((p) => `
    <button class="proj${p.dir === S.sel ? ' active' : ''}" type="button" data-dir="${esc(p.dir)}" title="${esc(p.dir)}">
      <span class="dot ${esc(p.status)}"></span>
      <span class="name">${esc(p.name)}</span>
      ${p.pending ? `<span class="badge">${p.pending}</span>` : '<span></span>'}
      <span class="sub">${esc(p.detail)}</span>
    </button>`).join('');
}

function renderHead() {
  const p = current();
  const el = $('#project-head');
  if (!p) { el.innerHTML = '<h1>steer</h1>'; return; }
  const sessions = p.sessions ? ` · ${p.sessions} session${p.sessions > 1 ? 's' : ''}` : '';
  el.innerHTML = `
    <h1>${esc(p.name)}</h1>
    <span class="path" title="${esc(p.dir)}">${esc(shortDir(p.dir))}</span>
    <span class="status-pill"><span class="dot ${esc(p.status)}"></span>${esc(p.detail)}${sessions}
      ${p.status === 'offline' ? '<button class="link" type="button" data-act="forget">Remove</button>' : ''}</span>`;
}

// ------------------------------------------------------------ inbox

function draftFor(r) {
  if (!S.drafts[r.id]) {
    S.drafts[r.id] = r.kind === 'decision'
      ? { picked: new Set(), custom: '', note: '', revealed: false }
      : { excluded: new Set(), notes: {}, openNotes: new Set(), purposes: {}, comment: '' };
  }
  return S.drafts[r.id];
}

function renderInbox() {
  const p = current();
  const reqs = p ? pendingFor(p.dir) : [];
  $('#inbox-count').textContent = reqs.length || '';
  const key = (p?.dir || '') + '|' + reqs.map((r) => r.id).join(',') + '|' + (p ? p.status + p.connected : '');
  if (key === S.inboxKey) return;
  S.inboxKey = key;
  const el = $('#tab-inbox');
  if (!reqs.length) { el.innerHTML = `<div class="wrap">${emptyInbox(p)}</div>`; return; }
  el.innerHTML = `<div class="wrap">${reqs.map((r) => (r.kind === 'decision' ? decisionCard(r) : planCard(r))).join('')}</div>`;
}

function emptyInbox(p) {
  if (!p) {
    return `<div class="empty"><h2>Waiting for Claude Code</h2>
      <p>Open a terminal in any project and run <code>claude</code>. With the steer plugin installed, the project shows up here and Claude brings its decisions to this page.</p></div>`;
  }
  if (!p.connected) {
    return `<div class="empty"><h2>No Claude Code session in this project</h2>
      <p>Start <code>claude</code> in <code>${esc(shortDir(p.dir))}</code>. Past decisions stay in the Decisions tab and in <code>.decisions/log.md</code>.</p></div>`;
  }
  return `<div class="empty"><h2>Nothing to decide right now</h2>
    <p>When Claude reaches a choice it would otherwise make for you, it asks here and waits.</p>
    <ol>
      <li>Start bigger work with <code>/steer:plan &lt;what you want&gt;</code> so every design decision is surfaced first.</li>
      <li>Run <code>/steer:map</code> once to have Claude describe every file. You can correct any description on the right.</li>
      <li>Press <kbd>a</kbd> to watch what Claude is doing right now.</li>
    </ol></div>`;
}

function decisionCard(r) {
  const p = r.payload || {};
  const d = draftFor(r);
  const opts = Array.isArray(p.options) ? p.options : [];
  const list = (items) => (Array.isArray(items) && items.length ? `<ul>${items.map((x) => `<li>${esc(x)}</li>`).join('')}</ul>` : '<ul></ul>');
  const options = opts.map((o, i) => {
    const hasPc = (o.pros && o.pros.length) || (o.cons && o.cons.length);
    const isPick = d.revealed && p.recommended && o.label === p.recommended;
    return `<button type="button" class="opt" data-opt="${i}" aria-pressed="${d.picked.has(i)}">
      <span class="key">${i + 1}</span>
      <span><span class="label">${esc(o.label)}</span>${isPick ? '<span class="pick">Claude\'s pick</span>' : ''}
        ${o.description ? `<div class="desc">${esc(o.description)}</div>` : ''}
        ${hasPc ? `<div class="pc"><div class="pros">${list(o.pros)}</div><div class="cons">${list(o.cons)}</div></div>` : ''}
      </span></button>`;
  }).join('');
  const reveal = p.recommended
    ? `<button class="link" type="button" data-act="reveal">${d.revealed ? 'Hide Claude\'s pick' : 'Show Claude\'s pick'}</button>`
    : '';
  return `<article class="card" data-req="${esc(r.id)}" data-kind="decision">
    <div class="card-head">
      <div class="eyebrow"><span class="tag needs">decision</span>${p.category ? `<span class="tag">${esc(p.category)}</span>` : ''}
        ${p.multi_select ? '<span class="tag">pick any</span>' : ''}<span>${esc(ago(r.created))}</span></div>
      <h2>${esc(p.question)}</h2>
      ${p.context ? `<p class="context">${esc(p.context)}</p>` : ''}
    </div>
    <div class="card-body">
      <div class="options" role="group" aria-label="Options">${options}</div>
      <div class="field"><label>Or answer in your own words</label>
        <textarea data-f="custom" rows="1" placeholder="A different option, or a condition on your choice">${esc(d.custom)}</textarea></div>
      <div class="field"><label>Why <span class="faint">(optional, goes into the decision log)</span></label>
        <textarea data-f="note" rows="1" placeholder="Your reasoning, so you and Claude remember it later">${esc(d.note)}</textarea></div>
    </div>
    <div class="card-foot">
      <button class="btn primary" type="button" data-act="submit">Decide <kbd>${MOD} ↵</kbd></button>
      ${reveal}
      <span class="spacer"></span>
      <button class="link" type="button" data-act="dismiss">Dismiss</button>
    </div>
  </article>`;
}

function planCard(r) {
  const p = r.payload || {};
  const d = draftFor(r);
  const files = Array.isArray(p.files) ? p.files : [];
  const rows = files.map((f) => {
    const out = d.excluded.has(f.path);
    const purpose = d.purposes[f.path] ?? f.purpose ?? '';
    const noteOpen = d.openNotes.has(f.path);
    return `<div class="pfile${out ? ' out' : ''}" data-path="${esc(f.path)}">
      <input type="checkbox" data-f="include" ${out ? '' : 'checked'} aria-label="Include ${esc(f.path)}">
      <span class="act ${esc(f.action)}">${esc(f.action)}</span>
      <span class="ppath">${esc(f.path)}</span>
      <button class="link" type="button" data-act="fnote">${d.notes[f.path] ? 'Edit note' : 'Note'}</button>
      <div class="pmeta">
        <div class="ppurpose" contenteditable="true" spellcheck="false" data-f="purpose"
          data-placeholder="What is this file for? (click to write)" title="What this file is for. Click to correct it.">${esc(purpose)}</div>
        <div class="pchange">${esc(f.change)}</div>
      </div>
      ${noteOpen ? `<div class="pnote"><textarea data-f="fnote" rows="1" placeholder="Note for Claude about this file">${esc(d.notes[f.path] || '')}</textarea></div>` : ''}
    </div>`;
  }).join('');
  const steps = Array.isArray(p.steps) && p.steps.length ? `<ol class="steps">${p.steps.map((s) => `<li>${esc(s)}</li>`).join('')}</ol>` : '';
  const risks = Array.isArray(p.risks) && p.risks.length
    ? `<div class="risks"><strong>Watch out</strong><ul>${p.risks.map((s) => `<li>${esc(s)}</li>`).join('')}</ul></div>` : '';
  const counts = files.reduce((m, f) => { m[f.action] = (m[f.action] || 0) + 1; return m; }, {});
  const summary = Object.entries(counts).map(([k, v]) => `${v} ${k}`).join(' · ');
  return `<article class="card" data-req="${esc(r.id)}" data-kind="plan">
    <div class="card-head">
      <div class="eyebrow"><span class="tag needs">plan</span><span>${esc(summary)}</span><span>${esc(ago(r.created))}</span></div>
      <h2>${esc(p.goal)}</h2>
      ${p.approach ? `<p class="plan-text context">${esc(p.approach)}</p>` : ''}
      ${steps}${risks}
    </div>
    <div class="card-body">
      <div class="pfiles">${rows}</div>
      <div class="field"><label>Feedback for Claude <span class="faint">(required to send back)</span></label>
        <textarea data-f="comment" rows="1" placeholder="What to change, or anything Claude should keep in mind">${esc(d.comment)}</textarea></div>
    </div>
    <div class="card-foot">
      <button class="btn primary" type="button" data-act="approve">Approve <kbd>${MOD} ↵</kbd></button>
      <button class="btn" type="button" data-act="revise">Send back</button>
      <span class="hint">Untick files Claude must not touch. Purposes you edit are saved as yours.</span>
      <span class="spacer"></span>
      <button class="link" type="button" data-act="dismiss">Dismiss</button>
    </div>
  </article>`;
}

function rerenderCard(card) {
  const r = (S.state?.requests || []).find((x) => x.id === card.dataset.req);
  if (!r) return;
  const html = r.kind === 'decision' ? decisionCard(r) : planCard(r);
  const tmp = document.createElement('div');
  tmp.innerHTML = html;
  const fresh = tmp.firstElementChild;
  fresh.style.animation = 'none';
  card.replaceWith(fresh);
  return fresh;
}

function toggleOption(card, i) {
  const r = S.state.requests.find((x) => x.id === card.dataset.req);
  if (!r) return;
  const d = draftFor(r);
  if (r.payload.multi_select) {
    if (d.picked.has(i)) d.picked.delete(i); else d.picked.add(i);
  } else {
    const was = d.picked.has(i);
    d.picked.clear();
    if (!was) d.picked.add(i);
  }
  $$('.opt', card).forEach((b) => b.setAttribute('aria-pressed', String(d.picked.has(Number(b.dataset.opt)))));
}

async function submitCard(card, act) {
  const r = S.state.requests.find((x) => x.id === card.dataset.req);
  if (!r) return;
  const d = draftFor(r);
  let answer;
  if (act === 'dismiss') {
    answer = { dismissed: true };
  } else if (r.kind === 'decision') {
    const labels = [...d.picked].sort((a, b) => a - b).map((i) => r.payload.options[i].label);
    if (!labels.length && !d.custom.trim()) { toast('Pick an option or write your own answer'); return; }
    answer = { choice: labels, custom: d.custom, note: d.note, revealed: d.revealed };
  } else {
    const verdict = act === 'revise' ? 'revise' : 'approve';
    const notes = Object.fromEntries(Object.entries(d.notes).filter(([, v]) => v.trim()));
    if (verdict === 'revise' && !d.comment.trim() && !Object.keys(notes).length) {
      toast('Say what should change before sending it back');
      $('textarea[data-f="comment"]', card)?.focus();
      return;
    }
    const original = Object.fromEntries((r.payload.files || []).map((f) => [f.path, f.purpose || '']));
    const purposes = Object.fromEntries(Object.entries(d.purposes).filter(([k, v]) => v.trim() !== (original[k] || '').trim()));
    answer = { verdict, excluded: [...d.excluded], comments: notes, purposes, comment: d.comment };
  }
  $$('button', card).forEach((b) => { b.disabled = true; });
  try {
    await api('/api/requests/answer', { id: r.id, answer });
    delete S.drafts[r.id];
    card.style.transition = 'opacity .15s, transform .15s';
    card.style.opacity = '0';
    card.style.transform = 'translateY(-4px)';
    toast(act === 'dismiss' ? 'Dismissed. Claude will ask in the terminal.' : 'Sent to Claude');
  } catch (e) {
    toast(e.message === 'already answered or withdrawn' ? 'Claude already moved on from this question' : `Could not send: ${e.message}`);
    $$('button', card).forEach((b) => { b.disabled = false; });
  }
  scheduleRefresh();
}

function bindInbox() {
  const el = $('#tab-inbox');
  el.addEventListener('click', (e) => {
    const card = e.target.closest('.card');
    if (!card) return;
    const opt = e.target.closest('.opt');
    if (opt) { toggleOption(card, Number(opt.dataset.opt)); return; }
    const btn = e.target.closest('[data-act]');
    if (!btn) return;
    const r = S.state.requests.find((x) => x.id === card.dataset.req);
    const act = btn.dataset.act;
    if (act === 'reveal') { const d = draftFor(r); d.revealed = !d.revealed; rerenderCard(card); return; }
    if (act === 'fnote') {
      const path = btn.closest('.pfile').dataset.path;
      const d = draftFor(r);
      if (d.openNotes.has(path)) d.openNotes.delete(path); else d.openNotes.add(path);
      const fresh = rerenderCard(card);
      $(`.pfile[data-path="${CSS.escape(path)}"] textarea`, fresh)?.focus();
      return;
    }
    submitCard(card, act === 'submit' ? 'approve' : act);
  });
  el.addEventListener('input', (e) => {
    const card = e.target.closest('.card');
    if (!card) return;
    const r = S.state.requests.find((x) => x.id === card.dataset.req);
    if (!r) return;
    const d = draftFor(r);
    const f = e.target.dataset.f;
    if (e.target.tagName === 'TEXTAREA') autosize(e.target);
    if (f === 'custom' || f === 'note' || f === 'comment') d[f] = e.target.value;
    if (f === 'fnote') d.notes[e.target.closest('.pfile').dataset.path] = e.target.value;
    if (f === 'purpose') d.purposes[e.target.closest('.pfile').dataset.path] = e.target.textContent;
  });
  el.addEventListener('change', (e) => {
    if (e.target.dataset.f !== 'include') return;
    const card = e.target.closest('.card');
    const r = S.state.requests.find((x) => x.id === card.dataset.req);
    const row = e.target.closest('.pfile');
    const d = draftFor(r);
    if (e.target.checked) d.excluded.delete(row.dataset.path); else d.excluded.add(row.dataset.path);
    row.classList.toggle('out', !e.target.checked);
  });
  el.addEventListener('keydown', (e) => {
    // Keep purposes single-line.
    if (e.target.dataset?.f === 'purpose' && e.key === 'Enter' && !(e.metaKey || e.ctrlKey)) { e.preventDefault(); e.target.blur(); }
  });
}

function autosize(t) { t.style.height = 'auto'; t.style.height = Math.min(t.scrollHeight + 2, 240) + 'px'; }

// ------------------------------------------------------------ activity

function renderActivity() {
  const el = $('#tab-activity');
  const p = current();
  if (!p) { el.innerHTML = ''; return; }
  if (S.activity.dir !== p.dir) { el.innerHTML = '<div class="wrap muted">Loading…</div>'; return; }
  const events = S.activity.events;
  if (!events.length) {
    el.innerHTML = `<div class="wrap"><div class="empty"><h2>No activity yet</h2>
      <p>Every prompt, file edit, command and question from Claude Code in this project shows up here as it happens. It is kept in memory only.</p></div></div>`;
    return;
  }
  const turns = [];
  let cur = { prompt: null, events: [] };
  for (const ev of events) {
    if (ev.kind === 'prompt') { if (cur.prompt || cur.events.length) turns.push(cur); cur = { prompt: ev, events: [] }; }
    else cur.events.push(ev);
  }
  turns.push(cur);
  turns.reverse();
  const html = turns.map((t) => `
    <section class="turn">
      ${t.prompt ? `<div class="turn-head"><div class="who"><span>You</span><span title="${esc(fullDate(t.prompt.t))}">${hhmm(t.prompt.t)}</span></div>${esc(t.prompt.text)}</div>` : ''}
      <ul class="feed">${t.events.map(eventRow).join('')}</ul>
    </section>`).join('');
  const before = el.scrollHeight;
  const top = el.scrollTop;
  el.innerHTML = `<div class="wrap">${html}</div>`;
  if (top > 0) el.scrollTop = top + (el.scrollHeight - before);
}

function pathLink(path) { return path ? `<button class="path-link" type="button" data-file="${esc(path)}">${esc(path)}</button>` : ''; }

function details(ev, summary, body) {
  return `<details data-ev="${ev.id}"${S.expanded.has(ev.id) ? ' open' : ''}><summary>${esc(summary)}</summary>${body}</details>`;
}

function eventRow(ev) {
  let body;
  switch (ev.kind) {
    case 'edit': {
      const n = ev.edits?.length || 0;
      body = `<div class="title">${esc(ev.title)} ${pathLink(ev.path)}</div>${details(ev, n > 1 ? `${n} changes` : 'Show change', renderDiff(ev.edits || []))}`;
      break;
    }
    case 'write': {
      const lines = (ev.content || '').split('\n');
      const shown = lines.slice(0, 120).join('\n');
      const more = lines.length > 120 ? `<div class="hint">${lines.length - 120} more lines. Open the file to read all of it.</div>` : '';
      body = `<div class="title">${esc(ev.title)} ${pathLink(ev.path)}</div>${details(ev, `${lines.length} lines`, renderDiff([{ old: '', new: shown }]) + more)}`;
      break;
    }
    case 'read':
      body = `<div class="title">${esc(ev.title)} ${pathLink(ev.path)}</div>`;
      break;
    case 'bash':
      body = `<div class="title">${esc(ev.title)}</div><code class="cmd">$ ${esc(ev.command)}</code>${ev.output ? details(ev, 'Output', `<pre class="block">${esc(ev.output)}</pre>`) : ''}`;
      break;
    case 'todo':
      body = `<div class="title">${esc(ev.title)}</div><ul class="todos">${(ev.todos || []).map((t) => `<li class="${esc(t.status)}">${esc(t.text)}</li>`).join('')}</ul>`;
      break;
    case 'tool':
      body = `<div class="title">${esc(ev.title)}</div>${ev.text ? details(ev, 'Input', `<pre class="block">${esc(ev.text)}</pre>`) : ''}`;
      break;
    default:
      body = `<div class="title">${esc(ev.title)}${ev.text ? ` <b>${esc(ev.text)}</b>` : ''}</div>`;
  }
  return `<li class="ev kind-${esc(ev.kind)}"><span class="time" title="${esc(fullDate(ev.t))}">${hhmm(ev.t)}</span><div class="what">${body}</div></li>`;
}

// ------------------------------------------------------------ decisions

function renderDecisions() {
  const el = $('#tab-decisions');
  const p = current();
  if (!p) { el.innerHTML = ''; return; }
  if (S.decisions.dir !== p.dir) { el.innerHTML = '<div class="wrap muted">Loading…</div>'; return; }
  const records = [...S.decisions.records].reverse();
  if (!records.length) {
    el.innerHTML = `<div class="wrap"><div class="empty"><h2>No decisions yet</h2>
      <p>Every decision you make here is saved to <code>.decisions/log.md</code> in the project. Claude reads it before asking again, and you can commit it.</p></div></div>`;
    return;
  }
  const q = S.decisions.filter.toLowerCase();
  const match = (r) => !q || JSON.stringify(r).toLowerCase().includes(q);
  const rows = records.filter(match).map(decisionRow).join('') || '<div class="muted">No matches.</div>';
  const hadFocus = document.activeElement?.id === 'dec-filter';
  el.innerHTML = `<div class="wrap">
    <div class="dec-tools"><input id="dec-filter" type="search" placeholder="Search decisions" value="${esc(S.decisions.filter)}">
      <span class="muted small">${records.length} recorded in <code>.decisions/log.md</code></span></div>
    ${rows}</div>`;
  if (hadFocus) { const i = $('#dec-filter'); i.focus(); i.setSelectionRange(i.value.length, i.value.length); }
}

function decisionRow(r) {
  const p = r.payload || {};
  const a = r.answer || {};
  const date = new Date(r.t).toLocaleDateString(undefined, { month: 'short', day: 'numeric', year: 'numeric' });
  if (r.kind === 'plan') {
    const files = p.files || [];
    const out = a.excluded || [];
    const verdict = a.verdict === 'approve' ? 'Approved' : 'Sent back';
    return `<div class="dec"><div class="dec-head"><span class="dec-id">${esc(r.id)}</span><span class="dec-q">Plan: ${esc(p.goal)}</span><span class="dec-date">${esc(date)}</span></div>
      <div class="dec-body"><div class="chosen"><b>${verdict}</b> · ${files.length - out.length} of ${files.length} files${out.length ? ` · excluded ${out.map(esc).join(', ')}` : ''}</div>
      ${a.comment ? `<div class="why">“${esc(a.comment)}”</div>` : ''}</div></div>`;
  }
  const chosen = (a.choice || []).join(', ');
  const others = (p.options || []).map((o) => o.label).filter((l) => !(a.choice || []).includes(l));
  return `<div class="dec"><div class="dec-head"><span class="dec-id">${esc(r.id)}</span><span class="dec-q">${esc(p.question)}</span><span class="dec-date">${esc(date)}</span></div>
    <div class="dec-body">
      ${chosen ? `<div class="chosen">Chose <b>${esc(chosen)}</b></div>` : ''}
      ${a.custom ? `<div class="chosen">${chosen ? 'Plus: ' : 'Answered: '}${esc(a.custom)}</div>` : ''}
      ${a.note ? `<div class="why">“${esc(a.note)}”</div>` : ''}
      <div class="alts">${others.length ? `Not chosen: ${others.map(esc).join(', ')}` : ''}${p.recommended ? `${others.length ? ' · ' : ''}Claude's pick: ${esc(p.recommended)}` : ''}</div>
    </div></div>`;
}

// ------------------------------------------------------------ files

function buildTree(list) {
  const root = { dirs: new Map(), files: [], count: 0 };
  for (const f of list) {
    const parts = f.p.split('/');
    let node = root;
    node.count++;
    for (let i = 0; i < parts.length - 1; i++) {
      if (!node.dirs.has(parts[i])) node.dirs.set(parts[i], { dirs: new Map(), files: [], count: 0, path: parts.slice(0, i + 1).join('/') });
      node = node.dirs.get(parts[i]);
      node.count++;
    }
    node.files.push({ ...f, name: parts[parts.length - 1] });
  }
  return root;
}

function fileRow(f, depth, label) {
  const active = f.p === S.selFile ? ' active' : '';
  return `<button class="row file${active}" type="button" data-path="${esc(f.p)}" style="padding-left:${8 + depth * 14 + 12}px" title="${esc(f.p)}">
    <span class="nm">${esc(label ?? f.name)}</span>
    <span class="pu${f.d ? '' : ' none'}">${esc(f.d || 'no description')}</span>
    <span class="flag ${esc(f.t || '')}">${esc(f.t || '')}</span></button>`;
}

function treeRows(node, depth, out) {
  const dirs = [...node.dirs.entries()].sort((a, b) => a[0].localeCompare(b[0]));
  for (const [name, d] of dirs) {
    const open = S.open.has(d.path);
    out.push(`<button class="row dir${open ? ' open' : ''}" type="button" data-dir="${esc(d.path)}" style="padding-left:${8 + depth * 14}px">
      <span class="nm">${esc(name)}</span><span class="pu">${d.count}</span><span></span></button>`);
    if (open) treeRows(d, depth + 1, out);
  }
  for (const f of node.files) out.push(fileRow(f, depth, null));
}

function renderTree() {
  const el = $('#tree');
  const list = S.files.list || [];
  const p = current();
  $('#files-stats').textContent = p && list.length ? `${S.files.described} of ${list.length} described` : '';
  if (!p) { el.innerHTML = ''; return; }
  if (S.files.dir !== p.dir) { el.innerHTML = '<div class="more">Loading…</div>'; return; }
  if (!list.length) { el.innerHTML = '<div class="more">No files.</div>'; return; }
  const q = S.filter.trim().toLowerCase();
  let rows = [];
  if (q || S.touchedOnly) {
    const hits = list.filter((f) => (!S.touchedOnly || f.t) && (!q || f.p.toLowerCase().includes(q) || (f.d || '').toLowerCase().includes(q)));
    rows = hits.slice(0, 500).map((f) => fileRow({ ...f, name: f.p }, 0, f.p));
    if (!hits.length) rows.push(`<div class="more">${S.touchedOnly ? 'No files changed in this dashboard session yet.' : 'No matches.'}</div>`);
    if (hits.length > 500) rows.push(`<div class="more">${hits.length - 500} more. Narrow the filter.</div>`);
  } else {
    treeRows(buildTree(list), 0, rows);
  }
  if (S.files.truncated) rows.push('<div class="more">Only the first 20,000 files are listed.</div>');
  const top = el.scrollTop;
  el.innerHTML = rows.join('');
  el.scrollTop = top;
}

function revealInTree(path) {
  const parts = path.split('/');
  for (let i = 1; i < parts.length; i++) S.open.add(parts.slice(0, i).join('/'));
  saved.set('open:' + S.sel, [...S.open]);
}

async function loadFile(path, keepScroll) {
  S.selFile = path;
  const p = current();
  if (!p) return;
  try {
    const data = await api(`/api/file?dir=${encodeURIComponent(p.dir)}&path=${encodeURIComponent(path)}`);
    S.fileView = { path, data };
  } catch {
    S.fileView = { path, data: { error: 'could not load' } };
  }
  renderFileDetail(keepScroll);
}

function renderFileDetail(keepScroll) {
  const el = $('#file-detail');
  const p = current();
  if (!p) { el.innerHTML = ''; return; }
  if (!S.selFile || !S.fileView) {
    const list = S.files.list || [];
    const missing = list.length - (S.files.described || 0);
    const changed = list.filter((f) => f.t);
    el.innerHTML = `<div class="muted">
      <p style="margin-top:0">Select a file to see what it is for and read it.</p>
      ${missing > 0 && list.length ? `<p>${missing} file${missing > 1 ? 's have' : ' has'} no description. Run <code>/steer:map</code> in Claude Code to have Claude draft them. Anything you edit here is marked as yours and Claude won't overwrite it.</p>` : ''}
      ${changed.length ? `<p>${changed.length} file${changed.length > 1 ? 's' : ''} changed since the dashboard started. Tick <b>Changed</b> above to list them.</p>` : ''}
    </div>`;
    return;
  }
  const f = (S.files.list || []).find((x) => x.p === S.selFile) || { p: S.selFile };
  const { data } = S.fileView;
  let preview;
  if (data.error) preview = `<p class="muted">${esc(data.error === 'not found' ? 'This file no longer exists.' : data.error)}</p>`;
  else if (data.binary) preview = `<p class="muted">Binary file, ${Math.round(data.size / 1024)} KB.</p>`;
  else {
    const lines = data.text.split('\n');
    const shown = lines.slice(0, 3000);
    preview = `<div class="code"><table>${shown.map((l, i) => `<tr><td class="ln">${i + 1}</td><td>${esc(l) || ' '}</td></tr>`).join('')}</table></div>
      ${lines.length > 3000 || data.truncated ? '<p class="hint">Preview cut short. Open the file in your editor for the rest.</p>' : ''}`;
  }
  const by = f.by === 'you' ? 'Written by you' : f.by === 'claude' ? 'Drafted by Claude. Edit it to make it yours.' : 'No description yet';
  const top = el.scrollTop;
  el.innerHTML = `
    <div class="fd-path">${esc(f.p)}${f.t ? ` <span class="flag ${esc(f.t)}">${f.t === 'A' ? 'new' : 'changed'}</span>` : ''}</div>
    <div class="fd-purpose"><textarea id="purpose-input" rows="2" placeholder="What is this file for? One line.">${esc(f.d || '')}</textarea>
      <div class="fd-meta"><span class="hint">${esc(by)}</span><button class="btn" type="button" id="purpose-save" hidden>Save</button></div></div>
    ${preview}`;
  if (keepScroll) el.scrollTop = top;
}

async function savePurpose() {
  const input = $('#purpose-input');
  const p = current();
  if (!input || !p || !S.selFile) return;
  try {
    await api('/api/purposes', { dir: p.dir, by: 'you', files: [{ path: S.selFile, purpose: input.value }] });
    $('#purpose-save').hidden = true;
    toast('Saved to .decisions/filemap.json');
  } catch (e) { toast(`Could not save: ${e.message}`); }
}

function bindFiles() {
  $('#tree').addEventListener('click', (e) => {
    const row = e.target.closest('.row');
    if (!row) return;
    if (row.dataset.dir) {
      const d = row.dataset.dir;
      if (S.open.has(d)) S.open.delete(d); else S.open.add(d);
      saved.set('open:' + S.sel, [...S.open]);
      renderTree();
      return;
    }
    S.selFile = row.dataset.path;
    $$('#tree .row.active').forEach((r) => r.classList.remove('active'));
    row.classList.add('active');
    loadFile(row.dataset.path);
  });
  $('#file-filter').addEventListener('input', (e) => { S.filter = e.target.value; renderTree(); });
  $('#touched-only').addEventListener('change', (e) => { S.touchedOnly = e.target.checked; renderTree(); });
  const detail = $('#file-detail');
  detail.addEventListener('input', (e) => { if (e.target.id === 'purpose-input') $('#purpose-save').hidden = false; });
  detail.addEventListener('click', (e) => { if (e.target.id === 'purpose-save') savePurpose(); });
  detail.addEventListener('keydown', (e) => {
    if (e.target.id === 'purpose-input' && e.key === 'Enter' && !e.shiftKey) { e.preventDefault(); savePurpose(); }
  });
  detail.addEventListener('focusout', (e) => {
    if (e.target.id === 'purpose-input' && !$('#purpose-save').hidden) savePurpose();
  });
}

function openFile(path) {
  revealInTree(path);
  S.filter = '';
  $('#file-filter').value = '';
  renderTree();
  loadFile(path);
  requestAnimationFrame(() => $(`#tree .row[data-path="${CSS.escape(path)}"]`)?.scrollIntoView({ block: 'nearest' }));
}

// ------------------------------------------------------------ chrome

function bindChrome() {
  $('#projects').addEventListener('click', (e) => {
    const b = e.target.closest('.proj');
    if (b) selectProject(b.dataset.dir);
  });
  $('#project-head').addEventListener('click', async (e) => {
    if (e.target.dataset.act !== 'forget') return;
    await api('/api/projects/forget', { dir: S.sel }).catch(() => {});
    scheduleRefresh();
  });
  $('#tabs').addEventListener('click', (e) => { const b = e.target.closest('[data-tab]'); if (b) setTab(b.dataset.tab); });
  $('#tab-activity').addEventListener('click', (e) => { const l = e.target.closest('[data-file]'); if (l) openFile(l.dataset.file); });
  $('#tab-activity').addEventListener('toggle', (e) => {
    const id = Number(e.target.dataset?.ev);
    if (!id) return;
    if (e.target.open) S.expanded.add(id); else S.expanded.delete(id);
  }, true);
  $('#tab-decisions').addEventListener('input', (e) => {
    if (e.target.id === 'dec-filter') { S.decisions.filter = e.target.value; renderDecisions(); }
  });

  const themes = ['system', 'light', 'dark'];
  const applyTheme = () => {
    if (S.theme === 'system') delete document.documentElement.dataset.theme;
    else document.documentElement.dataset.theme = S.theme;
    $('#theme-btn').textContent = `Theme: ${S.theme}`;
  };
  applyTheme();
  $('#theme-btn').addEventListener('click', () => {
    S.theme = themes[(themes.indexOf(S.theme) + 1) % themes.length];
    saved.set('theme', S.theme);
    applyTheme();
  });

  const alertsLabel = () => {
    const denied = 'Notification' in window && Notification.permission === 'denied';
    $('#alerts-btn').textContent = denied ? 'Desktop alerts: blocked' : `Desktop alerts: ${S.alerts ? 'on' : 'off'}`;
  };
  alertsLabel();
  $('#alerts-btn').addEventListener('click', async () => {
    if (!('Notification' in window)) { toast('This browser has no desktop notifications'); return; }
    if (!S.alerts && Notification.permission !== 'granted') await Notification.requestPermission();
    S.alerts = Notification.permission === 'granted' ? !S.alerts : false;
    saved.set('alerts', S.alerts);
    alertsLabel();
  });

  const keys = $('#keys');
  $('#keys-btn').addEventListener('click', () => { keys.hidden = false; });
  keys.addEventListener('click', (e) => { if (e.target === keys || e.target.dataset.close !== undefined) keys.hidden = true; });

  document.addEventListener('keydown', (e) => {
    const typing = e.target.closest?.('input, textarea, [contenteditable="true"]');
    if ((e.metaKey || e.ctrlKey) && e.key === 'Enter') {
      const card = e.target.closest?.('.card') || (S.tab === 'inbox' && $('#tab-inbox .card'));
      if (card) { e.preventDefault(); submitCard(card, 'approve'); }
      return;
    }
    if (e.key === 'Escape') {
      if (!keys.hidden) keys.hidden = true;
      else if (typing) e.target.blur();
      return;
    }
    if (typing || e.metaKey || e.ctrlKey || e.altKey) return;
    if (/^[1-6]$/.test(e.key) && S.tab === 'inbox') {
      const card = $('#tab-inbox .card[data-kind="decision"]');
      const i = Number(e.key) - 1;
      if (card && $(`.opt[data-opt="${i}"]`, card)) { e.preventDefault(); toggleOption(card, i); }
      return;
    }
    const tabKeys = { i: 'inbox', a: 'activity', d: 'decisions' };
    if (tabKeys[e.key]) { setTab(tabKeys[e.key]); return; }
    if (e.key === '/') { e.preventDefault(); $('#file-filter').focus(); return; }
    if (e.key === '?') { keys.hidden = !keys.hidden; return; }
    if (e.key === '[' || e.key === ']') {
      const list = S.state?.projects || [];
      const i = list.findIndex((p) => p.dir === S.sel);
      const next = list[(i + (e.key === ']' ? 1 : -1) + list.length) % list.length];
      if (next) selectProject(next.dir);
    }
  });

  bindResize();
}

function bindResize() {
  const root = document.documentElement;
  for (const k of ['left', 'right', 'detail']) {
    const v = saved.get('size:' + k, null);
    if (v) root.style.setProperty('--' + k, v);
  }
  $$('[data-resize]').forEach((g) => {
    g.addEventListener('pointerdown', (e) => {
      e.preventDefault();
      g.setPointerCapture(e.pointerId);
      g.classList.add('dragging');
      const kind = g.dataset.resize;
      const pane = $('.right');
      const move = (ev) => {
        let v;
        if (kind === 'left') v = `${Math.max(170, Math.min(420, ev.clientX))}px`;
        else if (kind === 'right') v = `${Math.max(260, Math.min(760, window.innerWidth - ev.clientX))}px`;
        else {
          const r = pane.getBoundingClientRect();
          v = `${Math.max(12, Math.min(85, ((r.bottom - ev.clientY) / r.height) * 100))}%`;
        }
        root.style.setProperty('--' + kind, v);
        saved.set('size:' + kind, v);
      };
      const up = () => { g.classList.remove('dragging'); g.removeEventListener('pointermove', move); g.removeEventListener('pointerup', up); };
      g.addEventListener('pointermove', move);
      g.addEventListener('pointerup', up);
    });
  });
}

// Refresh relative times on cards once a minute.
setInterval(() => { S.inboxKey = null; if (!document.activeElement?.closest?.('.card')) renderInbox(); }, 60000);

bindInbox();
bindFiles();
bindChrome();
setTab('inbox');
connect();
refresh();
