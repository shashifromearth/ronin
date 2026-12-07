// Ronin Desktop: what every screen shares. Screens register with R.screen(name, {...}); the hash
// picks one (#today, #task/github/<key>, #review, #history/<tracker>/<key>, #settings/you, #setup).
// Everything shown comes from the Rust side; text from trackers and Ronin is always escaped.
window.R = (() => {
  const invoke = window.__TAURI__ ? window.__TAURI__.core.invoke : null;
  const app = document.getElementById('app');
  const screens = {};
  let current = null;   // { name, params, screen }
  let busy = false;
  let toastTimer = null;
  let started = false;
  let lastHtml = '';

  const esc = (s) => String(s ?? '').replace(/[&<>"']/g, (c) => ({ '&': '&amp;', '<': '&lt;', '>': '&gt;', '"': '&quot;', "'": '&#39;' }[c]));

  function toast(text) {
    let el = document.querySelector('.toast');
    if (!el) { el = document.createElement('div'); el.className = 'toast'; el.setAttribute('role', 'status'); document.body.appendChild(el); }
    el.textContent = text;
    clearTimeout(toastTimer);
    toastTimer = setTimeout(() => el.remove(), 6000);
  }

  // Runs a command; shows its error as a toast and returns undefined then.
  async function call(cmd, args, quiet) {
    if (!invoke) { toast('Open this inside the Ronin app.'); return undefined; }
    if (!quiet) { busy = true; draw(); }
    try {
      return await invoke(cmd, args || {});
    } catch (e) {
      toast(String(e));
      return undefined;
    } finally {
      if (!quiet) { busy = false; draw(); }
    }
  }

  function draw() {
    if (!current) return;
    const focused = document.activeElement && document.activeElement.id;
    const caret = focused && document.activeElement.selectionStart;
    const html = current.screen.render(current.params);
    if (html === null || html === undefined) return;
    // A refresh that changes nothing leaves the page alone (focus, selection, hover).
    if (html === lastHtml) return;
    lastHtml = html;
    app.innerHTML = html;
    if (focused) {
      const el = document.getElementById(focused);
      if (el) { el.focus(); if (caret !== null && caret !== undefined && el.setSelectionRange) { try { el.setSelectionRange(caret, caret); } catch (e) { /* not a text field */ } } }
    }
  }

  function parse() {
    const parts = location.hash.replace(/^#\/?/, '').split('/');
    const name = parts.shift() || '';
    return { name, params: parts.map((p) => decodeURIComponent(p)) };
  }

  function route() {
    const { name, params } = parse();
    const screen = screens[name] || screens.today;
    const key = screens[name] ? name : 'today';
    const same = current && current.name === key && JSON.stringify(current.params) === JSON.stringify(params);
    if (!same) {
      if (current && current.screen.leave) current.screen.leave();
      current = { name: key, params, screen };
      document.querySelectorAll('.side .nav[data-screen]').forEach((a) => {
        const on = a.dataset.screen === (screen.nav || key);
        a.classList.toggle('on', on);
        if (on) a.setAttribute('aria-current', 'page'); else a.removeAttribute('aria-current');
      });
      document.body.classList.toggle('bare', !!screen.bare);
      window.scrollTo(0, 0);
      if (screen.enter) screen.enter(params);
    }
    draw();
  }

  // #task/github/acme%2Fapi%2312
  const link = (...parts) => '#' + parts.map((p) => encodeURIComponent(p)).join('/');
  const go = (hash) => { if (location.hash === hash) route(); else location.hash = hash; };

  function badge(id, n) {
    const el = document.getElementById(id);
    if (!el) return;
    el.hidden = !n;
    el.textContent = n || '';
  }

  document.addEventListener('click', (e) => {
    const out = e.target.closest('[data-url]');
    if (out) { e.preventDefault(); call('open_url', { url: out.dataset.url }, true); return; }
    const b = e.target.closest('[data-act]');
    if (!b || b.disabled || !current || !current.screen.act) return;
    current.screen.act(b.dataset.act, b, e);
  });
  document.addEventListener('keydown', (e) => {
    if (!current || !current.screen.key) return;
    const t = e.target;
    if (t && (t.tagName === 'INPUT' || t.tagName === 'TEXTAREA' || t.tagName === 'SELECT' || t.isContentEditable)) return;
    if (e.ctrlKey || e.metaKey || e.altKey) return;
    current.screen.key(e);
  });
  document.addEventListener('submit', (e) => e.preventDefault());
  window.addEventListener('hashchange', route);

  // Ronin says when something changes (the Rust side passes its events on as `ronin-changed`,
  // and `ronin-alive` while all is quiet), so the screen on show redraws then, not on a timer.
  // The timer is the fallback: every 30 s while Ronin is heard, every 3 s when it isn't.
  const listeners = [];
  let lastHeard = 0;
  let lastRefresh = 0;
  let soon = null;
  function refresh() {
    if (busy) { clearTimeout(soon); soon = setTimeout(refresh, 500); return; }
    lastRefresh = Date.now();
    if (current && current.screen.tick) current.screen.tick(current.params);
    listeners.forEach((f) => f());
  }
  const events = window.__TAURI__ && window.__TAURI__.event;
  if (events) {
    // Many changes at once (a run moving through its steps) become one redraw.
    events.listen('ronin-changed', () => { lastHeard = Date.now(); clearTimeout(soon); soon = setTimeout(refresh, 250); });
    events.listen('ronin-alive', () => { lastHeard = Date.now(); });
  }
  setInterval(() => {
    const heard = Date.now() - lastHeard < 60000;
    if (Date.now() - lastRefresh >= (heard ? 30000 : 3000)) refresh();
  }, 3000);

  // ---- "Start later": a day (today, tomorrow or a date) and a time, for Today and Task ----------
  const later = { day: '', date: '' };
  const pad = (n) => String(n).padStart(2, '0');
  const iso = (d) => d.getFullYear() + '-' + pad(d.getMonth() + 1) + '-' + pad(d.getDate());
  const PRESETS = ['11:00', '13:00', '15:00', '20:00'];
  function nowHhmm() { const d = new Date(); return pad(d.getHours()) + ':' + pad(d.getMinutes()); }
  function laterOpen() { later.day = PRESETS.some((t) => t > nowHhmm()) ? 'today' : 'tomorrow'; later.date = ''; }
  // o: { key, scheduled (a plan exists: offer Start now and Don't schedule), what ('Start' or 'Try again') }
  function laterHtml(o) {
    if (!later.day) laterOpen();
    const k = esc(o.key);
    const hhmm = nowHhmm();
    const day = (d, label) => '<button type="button" class="time' + (later.day === d ? ' on' : '') + '" data-act="later-day" data-day="' + d + '" aria-pressed="' + (later.day === d) + '">' + label + '</button>';
    const today = new Date();
    const max = new Date(today.getTime() + 90 * 864e5);
    let h = '<div class="times" role="group" aria-label="When to start"><div class="times-row"><b>' + esc(o.what || 'Start') + '</b>' +
      day('today', 'Today') + day('tomorrow', 'Tomorrow') +
      '<label class="small' + (later.day === 'date' ? ' on' : '') + '">or on <input id="t-date" type="date" min="' + iso(today) + '" max="' + iso(max) + '" value="' + esc(later.date) + '"></label></div>';
    h += '<div class="times-row"><b>at</b>' + PRESETS.map((t) => {
      const past = later.day === 'today' && t <= hhmm;
      return '<button type="button" class="time" data-act="plan" data-key="' + k + '" data-at="' + t + '"' + (past ? ' disabled title="Already past today"' : '') + '>' + (t === '20:00' ? 'Evening, 20:00' : t) + '</button>';
    }).join('') +
      '<label class="small">or <input id="t-other" type="time" value="16:30"></label><button type="button" class="time" data-act="plan-other" data-key="' + k + '">Set</button></div>';
    h += '<div class="times-row">' +
      (o.scheduled ? '<button type="button" class="outline" data-act="start-now" data-key="' + k + '">Start now instead</button><button type="button" class="ghost" data-act="unplan" data-key="' + k + '">Don’t schedule</button>' : '') +
      '<button type="button" class="ghost" data-act="close-times">Cancel</button>' +
      '<span class="small muted">Keep the computer on. Closing this window keeps Ronin running in the tray.</span></div></div>';
    return h;
  }
  // The day picked, for the `plan` command: `today`, `tomorrow` or `YYYY-MM-DD`.
  function laterDay() { return later.day === 'date' ? later.date : later.day; }
  document.addEventListener('change', (e) => {
    if (e.target && e.target.id === 't-date' && e.target.value) { later.day = 'date'; later.date = e.target.value; draw(); }
  });
  function laterAct(act, b) {
    if (act !== 'later-day') return false;
    later.day = b.dataset.day;
    draw();
    return true;
  }

  // The first answer says where to open: Setup on a first launch, else the role's screen.
  async function start() {
    if (started) return;
    started = true;
    if (!invoke) { app.innerHTML = '<p class="muted">Open this inside the Ronin app.</p>'; return; }
    let first = null;
    try { first = await invoke('get_today'); } catch (e) { /* Today shows the error */ }
    if (first && first.status === 'setup') { location.hash = '#setup'; }
    else if (!location.hash && first && first.role === 'reviewer') { location.hash = '#review'; }
    if (screens.today && first) screens.today.seed(first);
    route();
  }

  return {
    invoke, esc, toast, call, draw, go, link, badge, start,
    laterHtml, laterOpen, laterDay, laterAct,
    // Called on every change Ronin announces (and on the fallback timer), on any screen.
    onChange(f) { listeners.push(f); },
    get busy() { return busy; },
    screen(name, def) { screens[name] = def; },
    // Plain sentence pieces shared by screens.
    plural: (n, one, many) => n + ' ' + (n === 1 ? one : many),
    steps: ['Read the task', 'Make a plan', 'Make the change', 'Run the checks', 'Package for review', 'Reviewer decides'],
  };
})();
