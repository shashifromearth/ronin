// Settings (Connections, You, Schedule, Safety) and the first-launch Setup. Every change goes through the
// `ronin` CLI on the Rust side; a token typed here goes straight to Ronin's stdin and is never
// shown again.
{
  const { esc } = R;
  let view = null;
  let tokenFor = '';     // the account whose token box is open
  let loading = false;
  let daily = null;      // the Schedule tab as edited, saved with Save
  let signIn = null;     // Windows starts Ronin at sign-in (null: not known yet)

  async function load() {
    loading = true; R.draw();
    const next = await R.call('get_settings', {}, true);
    loading = false;
    if (next) view = next;
    R.draw();
  }

  const tabs = [['connections', 'Connections'], ['you', 'You'], ['schedule', 'Schedule'], ['autopilot', 'Autopilot'], ['safety', 'Safety']];

  async function loadDaily() {
    const d = await R.call('get_daily', {}, true);
    if (d) daily = d;
    R.draw();
    const a = await R.call('get_autopilot', {}, true);
    if (a) { signIn = a.startAtSignIn; R.draw(); }
  }

  function scheduleHtml(d) {
    const busy = R.busy ? ' disabled' : '';
    let h = '<form class="you daily"><div class="part"><label class="switch"><input type="checkbox" id="d-on"' + (d.on ? ' checked' : '') + ' data-act="d-on"><span></span></label>' +
      '<div><b>Start the next task at set times</b><span class="muted small">At each time Ronin checks for new tasks and starts the next one that’s ready for you, unless it’s still working on one of yours; then it waits for the next time.</span></div></div>';
    h += '<fieldset class="roles"><legend>Times</legend><div class="pills">' +
      (d.times.length ? d.times.map((t) => '<span class="pill at">' + esc(t) + ' <button type="button" class="x" data-act="d-del" data-t="' + esc(t) + '" aria-label="Remove ' + esc(t) + '">×</button></span>').join('') : '<span class="muted small">No times yet.</span>') +
      '</div><div class="actions"><input id="d-new" type="time" value="17:00" aria-label="A time to add"><button type="button" class="ghost" data-act="d-add">Add this time</button></div></fieldset>';
    h += '<label class="check"><input type="checkbox" id="d-wk"' + (d.weekdaysOnly ? ' checked' : '') + '> Monday to Friday only</label>';
    h += '<div class="actions"><button class="primary small-btn" data-act="d-save"' + busy + '>Save</button>' +
      (d.next ? '<span class="small muted">Next: ' + esc(d.next) + '</span>' : '') + '</div>';
    h += '<p class="small muted">The computer must be on and Ronin running; closing the window keeps it in the tray. A time missed by more than two hours (the computer was asleep) is skipped. While Autopilot is on these times wait, since Autopilot picks the next task itself; while Ronin is asleep they pass without a start. Tasks you plan one by one, with Start later on Today, are kept by Ronin itself and start even after a restart.</p></form>';
    h += '<div class="you"><div class="part"><label class="switch"><input type="checkbox" data-act="signin"' + (signIn ? ' checked' : '') + (signIn === null || R.busy ? ' disabled' : '') + '><span></span></label>' +
      '<div><b>Start Ronin when I sign in to Windows</b><span class="muted small">It opens in the tray, window hidden, so planned tasks, daily times and Autopilot carry on after a restart.</span></div></div></div>';
    return h;
  }

  function readDaily() {
    if (!daily) return;
    const on = document.getElementById('d-on');
    const wk = document.getElementById('d-wk');
    if (on) daily.on = on.checked;
    if (wk) daily.weekdaysOnly = wk.checked;
  }
  const groups = [['code', 'Code'], ['tickets', 'Tickets'], ['messages', 'Messages'], ['model', 'The model Ronin thinks with']];

  function accountHtml(a) {
    const busy = R.busy ? ' disabled' : '';
    let action = '';
    if (a.action === 'sign_in') action = '<button class="outline" data-act="sign-in" data-id="' + a.id + '"' + busy + '>Sign in</button>';
    else if (a.action === 'use_cli') action = '<button class="outline" data-act="use-cli" data-id="' + a.id + '"' + busy + '>Use that sign-in</button>';
    if (a.secret && a.action !== null && tokenFor !== a.id) {
      action += '<button class="ghost" data-act="token-open" data-id="' + a.id + '">' + (a.connected && a.action === 'token' ? 'Replace token' : 'Add a token') + '</button>';
    }
    let box = '';
    if (tokenFor === a.id) {
      box = '<form class="tokenbox" data-act="none"><label class="field"><span>' + esc(a.secretLabel) + '</span>' +
        '<input id="token-value" type="password" autocomplete="off" spellcheck="false" placeholder="Paste it here"></label>' +
        '<div class="actions"><button class="primary small-btn" data-act="token-save" data-secret="' + esc(a.secret) + '"' + busy + '>Save</button><button class="ghost" data-act="token-close">Cancel</button></div>' +
        '<p class="small muted">Saved in Windows Credential Manager, never in a file. Ronin restarts to use it.</p></form>';
    }
    return '<li class="acct"><span class="state ' + (a.connected ? 'ok' : '') + '" aria-hidden="true">' + (a.connected ? '✓' : '○') + '</span>' +
      '<div class="acct-body"><b>' + esc(a.name) + '</b><span class="muted small">' + esc(a.how) + '</span></div><div class="actions">' + action + '</div>' + box + '</li>';
  }

  function partHtml(p) {
    const na = p.on === null || p.on === undefined;
    return '<li class="part"><label class="switch"><input type="checkbox" data-act="part" data-part="' + esc(p.part) + '"' + (p.on ? ' checked' : '') + (na || R.busy ? ' disabled' : '') + '><span></span></label>' +
      '<div><b>' + esc(p.label) + '</b><span class="muted small">' + esc(na ? p.detail : p.help) + '</span></div></li>';
  }

  function connectionsHtml(c) {
    let h = '<div class="row"><p class="muted small">Sign-ins and tokens Ronin uses. Nothing here is sent anywhere until Ronin works on a task.</p>' +
      '<button class="ghost" data-act="reload"' + (loading ? ' disabled' : '') + '>' + (loading ? 'Checking…' : 'Check again') + '</button></div>';
    groups.forEach(([g, title]) => {
      const list = c.accounts.filter((a) => a.group === g);
      if (list.length) h += '<h3>' + esc(title) + '</h3><ul class="accts">' + list.map(accountHtml).join('') + '</ul>';
    });
    const facts = c.settings.filter(([k]) => ['Model', 'Tickets', 'Writes code'].includes(k));
    if (facts.length) h += '<h3>What Ronin uses now</h3><dl class="facts">' + facts.map(([k, v]) => '<dt>' + esc(k) + '</dt><dd>' + esc(v) + '</dd>').join('') + '</dl>';
    if (c.parts.length) h += '<h3>Optional parts</h3><ul class="parts">' + c.parts.map(partHtml).join('') + '</ul>';
    return h;
  }

  function youHtml(v) {
    const role = v.role || 'operator';
    return '<form class="you"><label class="field"><span>Your name in the trackers</span><input id="me" value="' + esc(v.me || '') + '" placeholder="For example: asha">' +
      '<span class="small muted">Today shows only tasks assigned to this name. Leave it empty to see every open task.</span></label>' +
      '<fieldset class="roles"><legend>When Ronin opens</legend>' +
      '<label><input type="radio" name="role" value="operator"' + (role === 'operator' ? ' checked' : '') + '> <b>Today</b> <span class="muted small">I start tasks</span></label>' +
      '<label><input type="radio" name="role" value="reviewer"' + (role === 'reviewer' ? ' checked' : '') + '> <b>Reviewer view</b> <span class="muted small">I review Ronin’s work</span></label></fieldset>' +
      '<button class="primary small-btn" data-act="save-you"' + (R.busy ? ' disabled' : '') + '>Save</button></form>';
  }

  function safetyHtml(c) {
    const pick = (k) => (c.settings.find(([n]) => n === k) || [])[1];
    let h = '<dl class="facts">';
    [['Sending', 'Sending'], ['Cost cap', 'Cost cap'], ['Data', 'Where Ronin keeps its records']].forEach(([k, label]) => {
      const v = pick(k);
      if (v) h += '<dt>' + esc(label) + '</dt><dd>' + esc(v) + '</dd>';
    });
    h += '</dl><p class="muted small">Every change Ronin makes goes to a reviewer as a draft, and every reply waits for a person to post it. These rules live in Ronin’s settings file' +
      (c.config ? ' (<code>' + esc(c.config) + '</code>)' : '') + '; change them there or with <code>ronin enable</code> in a terminal.</p>';
    return h;
  }

  function render(params) {
    const tab = tabs.some(([k]) => k === params[0]) ? params[0] : 'connections';
    let h = '<header class="top"><div><p class="date">Settings</p><h1>Settings</h1></div></header>';
    // Sleep is on every tab: it stops everything, whatever is being looked at.
    h += R.away.sleepHtml();
    h += '<nav class="tabs" aria-label="Settings">' + tabs.map(([k, l]) => '<a href="#settings/' + k + '" class="' + (k === tab ? 'on' : '') + '"' + (k === tab ? ' aria-current="page"' : '') + '>' + l + '</a>').join('') + '</nav>';
    // Daily start times are this app's own setting: no need to wait for Ronin, and they save in
    // sample mode too.
    if (tab === 'schedule') return h + (daily ? scheduleHtml(daily) : '<div class="skeleton"></div>');
    if (tab === 'autopilot') return h + R.away.autopilotHtml();
    if (!view) return h + '<div class="skeleton"></div>';
    if (view.why) h += '<p class="note' + (view.status === 'sample' ? '' : ' warn') + '">' + esc(view.why) + '</p>';
    if (tab === 'you') return h + youHtml(view);
    if (!view.connections) return h + (loading ? '<div class="skeleton"></div>' : '');
    return h + (tab === 'safety' ? safetyHtml(view.connections) : connectionsHtml(view.connections));
  }

  async function changed(cmd, args, said) {
    if (await R.call(cmd, args) === undefined) return;
    R.toast(said);
    tokenFor = '';
    setTimeout(load, 1500);
  }

  R.screen('settings', {
    enter() { tokenFor = ''; loadDaily(); R.away.load(); if (!view) load(); else R.draw(); },
    render,
    act(act, b, e) {
      const id = b.dataset.id;
      if (R.away.act(act, b)) { /* Sleep and Autopilot */ }
      else if (act === 'signin') {
        const want = b.checked;
        R.call('set_start_at_sign_in', { on: want }).then((now) => {
          if (now !== undefined) { signIn = now; R.toast(now ? 'Ronin starts when you sign in to Windows.' : 'Ronin no longer starts by itself.'); }
          R.draw();
        });
      }
      else if (act === 'd-on') readDaily();
      else if (act === 'd-add') {
        readDaily();
        const t = (document.getElementById('d-new') || {}).value;
        if (t && !daily.times.includes(t)) { daily.times = daily.times.concat([t]).sort(); }
        R.draw();
      } else if (act === 'd-del') { readDaily(); daily.times = daily.times.filter((t) => t !== b.dataset.t); R.draw(); }
      else if (act === 'd-save') {
        e.preventDefault();
        readDaily();
        R.call('save_daily', { on: daily.on, times: daily.times, weekdaysOnly: daily.weekdaysOnly }).then((d) => {
          if (d === undefined) return;
          daily = d;
          R.toast(d.on ? 'Saved. ' + (d.next ? 'Next start: ' + d.next + '.' : '') : 'Saved. Ronin won’t start tasks by itself.');
          R.draw();
        });
      } else if (act === 'reload') load();
      else if (act === 'token-open') { tokenFor = id; R.draw(); const t = document.getElementById('token-value'); if (t) t.focus(); }
      else if (act === 'token-close') { tokenFor = ''; R.draw(); }
      else if (act === 'token-save') {
        e.preventDefault();
        const input = document.getElementById('token-value');
        const value = input ? input.value : '';
        if (input) input.value = '';
        changed('set_secret', { name: b.dataset.secret, value }, 'Saved. Ronin is restarting to use it.');
      } else if (act === 'sign-in') {
        R.call('sign_in', { which: id }).then((r) => {
          if (r !== undefined) R.toast('Finish signing in in the window that opened, then press Check again.');
        });
      } else if (act === 'use-cli') {
        changed('set_part', { part: id === 'github' ? 'gh-login' : 'az-login', on: true }, 'Done. Ronin is restarting to use that sign-in.');
      } else if (act === 'part') {
        changed('set_part', { part: b.dataset.part, on: b.checked }, 'Saved. Ronin is restarting to use it.');
      } else if (act === 'save-you') {
        e.preventDefault();
        const me = document.getElementById('me').value;
        const role = (document.querySelector('input[name=role]:checked') || {}).value || 'operator';
        R.call('save_profile', { me, role }).then((r) => {
          if (r === undefined) return;
          view.me = me.trim() || null; view.role = role;
          R.toast('Saved. Press Check for new tasks on Today to fetch only yours.');
          R.draw();
        });
      }
    },
  });

  // ---- Setup (first launch) ---------------------------------------------------------------------

  let setup = null;
  let role = 'operator';
  let working = false;

  R.screen('setup', {
    bare: true,
    async enter() {
      setup = await R.call('get_setup', {}, true);
      if (setup === null) { R.go('#today'); return; }
      R.draw();
    },
    render() {
      if (!setup) return '<div class="setup"><h1>Welcome to Ronin</h1><p class="muted">Looking at this computer…</p><div class="skeleton"></div></div>';
      let h = '<div class="setup"><svg width="44" height="44" viewBox="0 0 28 28" aria-hidden="true"><rect width="28" height="28" rx="8" fill="#0F6461"></rect><path d="M8 19 L14 8 L20 19 Z" fill="none" stroke="#F7F6F2" stroke-width="2.2" stroke-linejoin="round"></path></svg>' +
        '<h1>Welcome to Ronin</h1><p class="lead">Ronin works on your tasks and hands every change to a reviewer. Here’s what it found on this computer.</p>';
      h += '<ul class="found">' + setup.items.map((i) => '<li class="' + (i.found ? 'ok' : '') + '"><span class="state ' + (i.found ? 'ok' : '') + '">' + (i.found ? '✓' : '○') + '</span><div><b>' + esc(i.name) + '</b><span class="muted small">' + esc(i.detail) + '</span></div></li>').join('') + '</ul>';
      if (setup.later.length) h += '<p class="small muted">Nothing else is needed to start. ' + esc(setup.later.join(' and ')) + ' can be added later in Settings.</p>';
      h += '<label class="field"><span>Your name in the trackers</span><input id="setup-me" value="' + esc(setup.name || '') + '"><span class="small muted">So Today shows the tasks assigned to you.</span></label>';
      h += '<fieldset class="roles big"><legend>What do you do?</legend>' +
        '<button type="button" class="role' + (role === 'operator' ? ' on' : '') + '" data-act="role" data-role="operator" aria-pressed="' + (role === 'operator') + '"><b>I start tasks</b><span>Ronin opens on Today</span></button>' +
        '<button type="button" class="role' + (role === 'reviewer' ? ' on' : '') + '" data-act="role" data-role="reviewer" aria-pressed="' + (role === 'reviewer') + '"><b>I review Ronin’s work</b><span>Ronin opens on the reviewer’s view</span></button></fieldset>';
      h += '<button class="primary wide" data-act="finish"' + (working ? ' disabled' : '') + '>' + (working ? 'Setting up… (up to a minute)' : 'Start Ronin') + '</button>' +
        '<p class="small muted">This writes Ronin’s settings file with what was found. Nothing is installed and nothing is sent anywhere.</p></div>';
      return h;
    },
    async act(act, b) {
      if (act === 'role') { role = b.dataset.role; R.draw(); }
      else if (act === 'finish') {
        const me = document.getElementById('setup-me').value;
        working = true; R.draw();
        const done = await R.call('finish_setup', { me, role }, true);
        working = false;
        if (done !== undefined) { R.toast('Ronin is starting.'); R.go(role === 'reviewer' ? '#review' : '#today'); }
        else R.draw();
      }
    },
  });
}
