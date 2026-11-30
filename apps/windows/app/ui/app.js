// The window (docs/design/windows.md §11.4, §20). State comes from the Rust side as one object
// ("state" events and the `state` command); this file only draws it and sends the person's
// choices back. Every text is set with textContent; the only markup inserted is the QR code,
// which the app draws itself from the server's link.
const { invoke } = window.__TAURI__.core;
const { listen } = window.__TAURI__.event;
const $ = (id) => document.getElementById(id);

const SENTENCE = {
  connected: 'Connected', connecting: 'Connecting…', off: 'Off', notPaired: 'Not paired',
  refused: 'This PC was unpaired', blocked: 'Stopped: the runner failed its check',
};
const SHAPE = { blocked: '■ needs you', working: '● working', done: '✓ done', idle: '○ idle' };

let last = null;
let view = 'home'; // home | settings
let tab = 'guardrails';
try { tab = localStorage.getItem('tab') || tab; } catch { /* storage may be unavailable */ }

function el(tag, cls, text) {
  const e = document.createElement(tag);
  if (cls) e.className = cls;
  if (text != null) e.textContent = text;
  return e;
}

function card(c) {
  const b = el('button', `card ${c.status || 'shell'}`);
  const kind = c.agent || 'shell';
  b.setAttribute('aria-label', `${c.name}, ${kind}, ${c.status ? SHAPE[c.status].slice(2) : 'shell'}, in ${c.workspace}. Opens in the browser.`);
  b.title = c.cwd ? `${c.name} · ${c.cwd}` : c.name;
  const thumb = el('pre', 'thumb');
  thumb.setAttribute('aria-hidden', 'true');
  thumb.textContent = c.preview.length ? c.preview.join('\n') : c.name;
  const foot = el('div', 'foot');
  foot.append(el('span', `dot ${c.status || ''}`), el('span', 'state', c.status ? SHAPE[c.status] : '○ shell'));
  foot.append(el('span', 'where', `${c.name === kind ? kind : `${c.name} · ${kind}`} · ${c.workspace}`));
  b.append(thumb, foot);
  b.addEventListener('click', () => invoke('open_pane', { paneId: c.paneId }).catch(showError));
  return b;
}

function plusCard() {
  const b = el('button', 'card plus');
  b.setAttribute('aria-label', 'New session');
  b.append(el('span', 'big', '+'), el('span', 'muted', 'New session'));
  b.addEventListener('click', openSheet);
  return b;
}

function drawDashboard(s) {
  const needs = s.cards.filter((c) => c.status === 'blocked');
  const rest = s.cards.filter((c) => c.status !== 'blocked');
  $('needs-wrap').hidden = needs.length === 0;
  $('needs').replaceChildren(...needs.map(card));
  $('sessions-label').hidden = needs.length === 0;
  $('cards').replaceChildren(...rest.map(card), plusCard());
  const note = s.status !== 'connected' && s.status !== 'connecting'
    ? 'The runner is not running, so this PC\'s sessions cannot be listed.'
    : s.cardsError ? `Sessions are not available yet: ${s.cardsError}`
      : s.cards.length === 0 ? 'No sessions yet. Start one with +.' : '';
  $('cards-note').hidden = !note;
  $('cards-note').textContent = note;
}

function isoStateText(iso) {
  switch (iso.phase) {
    case 'checking': return 'Checking…';
    case 'noHelper': return 'Needs the helper service the tmuxedo installer adds (an administrator, once).';
    case 'notSetUp': return 'Not set up yet.';
    case 'ready': return `Ready · terminal holder ${iso.holderRunning ? 'running' : 'stopped'} · runner ${iso.runnerRunning ? 'running' : 'stopped'}`;
    case 'failed': return `Not available: ${iso.message}`;
    default: return '';
  }
}

function drawIsolation(s) {
  const iso = s.iso;
  const separate = s.settings.isolation === 'separateUser';
  const ready = iso.phase === 'ready';
  const busy = !!s.isoBusy;
  $('iso-full').classList.toggle('on', !separate);
  $('iso-sep').classList.toggle('on', separate);
  $('iso-sep').classList.toggle('off', iso.phase === 'noHelper');
  $('iso-state').textContent = isoStateText(iso);
  $('iso-to-full').hidden = !separate;
  $('iso-to-sep').hidden = separate || iso.phase === 'noHelper' || iso.phase === 'checking';
  $('iso-setup').hidden = !(separate && (iso.phase === 'notSetUp' || iso.phase === 'failed'));
  for (const b of ['iso-to-full', 'iso-to-sep', 'iso-setup', 'iso-grant', 'iso-remove']) $(b).disabled = busy;
  $('iso-busy').hidden = !busy;
  $('iso-busy').textContent = s.isoBusy || '';
  $('iso-error').hidden = !s.isoError;
  $('iso-error').textContent = s.isoError || '';
  $('iso-folders').hidden = !ready;
  const grants = s.settings.grants || [];
  $('grants-none').hidden = grants.length > 0;
  $('grants').replaceChildren(...grants.map((g) => {
    const li = el('li');
    const name = el('span', null, g);
    name.title = g;
    const b = el('button', 'ghost', 'Revoke');
    b.disabled = busy;
    b.setAttribute('aria-label', `Revoke ${g}`);
    b.addEventListener('click', () => invoke('iso_revoke', { path: g }).catch(showError));
    li.append(name, b);
    return li;
  }));
}

function drawSettings(s) {
  for (const b of document.querySelectorAll('[data-tab]')) {
    const on = b.dataset.tab === tab;
    b.setAttribute('aria-selected', on ? 'true' : 'false');
    b.classList.toggle('on', on);
  }
  for (const p of document.querySelectorAll('[data-pane]')) p.hidden = p.dataset.pane !== tab;
  const st = s.settings;
  $('observe').checked = st.observeOnly;
  $('confirm-on').checked = st.confirmOnPc;
  $('confirm-more').hidden = !st.confirmOnPc;
  $('confirm-timeout').value = String(st.confirmTimeout);
  $('account').textContent = st.allowUser
    ? `Serves only account ${st.allowUser} (pinned at the first connection).`
    : 'The account this PC serves is pinned at its first connection.';
  const a = s.about;
  const rows = [
    ['App', a.appVersion],
    ['Runner', a.runnerVersion || '—'],
    ['Holder build', a.holderBuild || '—'],
    ['Signature', a.signature || '—'],
    ['Windows', a.os || '—'],
    ['Model', a.model || '—'],
  ];
  if (s.machine) {
    rows.push(['Paired as', `${s.machine.name} (${s.machine.method})`]);
    rows.push(['Key', s.machine.keyStorage === 'software' ? 'Not hardware-bound (this PC has no TPM)' : "In this PC's TPM"]);
    rows.push(['Connection proofs', `${s.signedProofs} signed since the app started`]);
  }
  $('facts').replaceChildren(...rows.flatMap(([k, v]) => [el('dt', null, k), el('dd', null, v)]));
  $('unpair').hidden = !s.machine;
  drawIsolation(s);
}

function draw(s) {
  last = s;
  const pairing = s.pairing.phase;
  const paired = !!s.machine && s.status !== 'refused';
  const waiting = !paired && (pairing === 'waiting' || pairing === 'starting');

  $('dot').className = `dot ${s.tray}`;
  $('title').textContent = s.machine ? s.machine.name : 'tmuxedo';
  const needs = s.needsYou ? ` · ${s.needsYou} need${s.needsYou === 1 ? 's' : ''} you` : '';
  $('sentence').textContent = (SENTENCE[s.status] || s.status) + needs;
  $('bell').setAttribute('aria-pressed', s.settings.notifications ? 'true' : 'false');
  $('bell').textContent = s.settings.notifications ? '🔔' : '🔕';
  $('bell').title = s.settings.notifications ? 'Notifications on' : 'Notifications off';
  $('gear').setAttribute('aria-pressed', view === 'settings' ? 'true' : 'false');

  const home = view === 'home';
  $('unpaired').hidden = !home || paired || waiting;
  $('waiting').hidden = !home || paired || !waiting;
  $('dashboard').hidden = !home || !paired;
  $('settings').hidden = home;
  $('pair').disabled = pairing === 'starting';
  $('pair').textContent = pairing === 'starting' ? 'Starting…' : 'Pair this PC';

  if (s.screen) {
    $('qr').innerHTML = s.screen.qrSvg; // generated by the app from the server's link, never from page input
    $('code').textContent = s.screen.matchCode;
    $('software-key').hidden = s.screen.keyStorage !== 'software';
  }
  $('opened').hidden = !(pairing === 'waiting' && s.pairing.opened);
  $('passkey').disabled = s.passkeyBusy || pairing !== 'waiting';
  $('passkey').textContent = s.passkeyBusy ? 'Waiting for Windows Hello…' : 'Use a passkey';

  if (paired && home) drawDashboard(s);
  if (!home) drawSettings(s);

  const failed = pairing === 'failed' ? s.pairing.message : null;
  $('error').hidden = !failed;
  $('error').textContent = failed || '';
  $('message').hidden = !s.message;
  $('message').textContent = s.message || '';
  drawConfirm(s.confirm, s);
}

let ticking = null;
function drawConfirm(qs, s) {
  const q = qs && qs[0];
  $('confirm').hidden = !q;
  clearInterval(ticking);
  $('confirm-note').hidden = !s.confirmNote;
  $('confirm-note').textContent = s.confirmNote || '';
  $('allow').disabled = s.confirmBusy;
  $('allow').textContent = s.confirmBusy ? 'Waiting for Windows Hello…' : 'Allow…';
  if (!q) return;
  const again = $('confirm').dataset.ticket === q.ticket;
  $('confirm').dataset.ticket = q.ticket;
  $('confirm-what').textContent = `Someone wants to take control (${q.what}) in session ${q.pane}.`;
  const tick = () => {
    const left = Math.max(0, Math.round((q.deadlineMs - Date.now()) / 1000));
    $('confirm-left').textContent = `${left} s left`;
  };
  tick();
  ticking = setInterval(tick, 1000);
  if (!again) $('deny').focus();
}

function showError(e) {
  $('error').hidden = false;
  $('error').textContent = String(e);
}

async function openSheet() {
  $('sheet').hidden = false;
  $('shells').replaceChildren(el('p', 'muted', 'Looking for shells…'));
  try {
    const offers = await invoke('shell_offers');
    const groups = ['Windows', 'Linux'].map((g) => [g, offers.filter((o) => o.group === g)]).filter(([, l]) => l.length);
    $('shells').replaceChildren(...groups.flatMap(([g, list]) => [
      el('h3', 'label', g),
      ...list.map((o) => {
        const b = el('button', 'shell', o.label);
        b.addEventListener('click', async () => {
          b.disabled = true;
          try { await invoke('new_session', { id: o.id }); closeSheet(); } catch (e) { showError(e); b.disabled = false; }
        });
        return b;
      }),
    ]));
    const first = $('shells').querySelector('button');
    if (first) first.focus();
  } catch (e) {
    $('shells').replaceChildren(el('p', 'warn', String(e)));
  }
}
function closeSheet() { $('sheet').hidden = true; }

function set(change) { invoke('set_settings', { change }).catch(showError); }

$('pair').addEventListener('click', () => invoke('pair_begin').catch(showError));
$('cancel').addEventListener('click', () => invoke('pair_cancel').catch(showError));
$('passkey').addEventListener('click', () => invoke('pair_passkey').catch(showError));
$('browser').addEventListener('click', async () => {
  const s = await invoke('state');
  if (s.screen) invoke('open_link', { url: s.screen.browserUrl }).catch(showError);
});
$('unpair').addEventListener('click', () => {
  if (window.confirm('Unpair this PC? tmuxedo will stop running terminals here until you pair it again.')) {
    invoke('unpair').catch(showError);
  }
});
$('kill').addEventListener('click', () => {
  if (window.confirm('Kill switch: end every terminal on this PC now and delete its credential? You will have to pair it again.')) {
    invoke('kill_switch').catch(showError);
  }
});
$('gear').addEventListener('click', () => { view = view === 'home' ? 'settings' : 'home'; if (last) draw(last); });
$('bell').addEventListener('click', () => last && set({ notifications: !last.settings.notifications }));
$('observe').addEventListener('change', (e) => set({ observeOnly: e.target.checked }));
$('confirm-on').addEventListener('change', (e) => set({ confirmOnPc: e.target.checked }));
$('confirm-timeout').addEventListener('change', (e) => set({ confirmTimeout: Number(e.target.value) }));
for (const b of document.querySelectorAll('[data-tab]')) {
  b.addEventListener('click', () => {
    tab = b.dataset.tab;
    try { localStorage.setItem('tab', tab); } catch { /* storage may be unavailable */ }
    if (tab === 'isolation') invoke('iso_refresh').catch(showError);
    if (last) draw(last);
  });
}
$('log-box').addEventListener('toggle', async () => {
  if ($('log-box').open) $('log').textContent = (await invoke('runner_log')).join('\n') || 'Nothing yet.';
});
$('sheet-close').addEventListener('click', closeSheet);
$('sheet').addEventListener('click', (e) => { if (e.target === $('sheet')) closeSheet(); });
document.addEventListener('keydown', (e) => { if (e.key === 'Escape' && !$('sheet').hidden) closeSheet(); });
const answer = (allow) => invoke('confirm_answer', { ticket: $('confirm').dataset.ticket, allow }).catch(showError);
const isoCall = (cmd) => invoke(cmd).catch(showError);
$('iso-to-sep').addEventListener('click', () => {
  if (window.confirm('Move terminals to the separate user? tmuxedo runs every terminal as the hidden standard Windows user “tmuxedo”. Your current terminals END. Grant your project folders afterwards, and sign agents in once more as that user.')) isoCall('iso_move');
});
$('iso-to-full').addEventListener('click', () => {
  if (window.confirm('Switch to full access? Terminals will run as you. Anything typed in them, by you, an agent, or anyone who takes control from tmuxedo, can read your files, your .ssh and your saved credentials, and change anything you can. The separate user\'s terminals end now.')) isoCall('iso_full');
});
$('iso-setup').addEventListener('click', () => isoCall('iso_setup'));
$('iso-grant').addEventListener('click', () => isoCall('iso_grant'));
$('iso-remove').addEventListener('click', () => {
  if (window.confirm('Remove the separate user? Its terminals end, and its profile (with its agents\' logins) and every folder grant are deleted. Terminals then run as you.')) isoCall('iso_remove');
});
$('deny').addEventListener('click', () => answer(false));
$('allow').addEventListener('click', () => answer(true));

listen('state', (e) => draw(e.payload));
invoke('state').then(draw).catch(showError);
