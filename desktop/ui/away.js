// For when you're not at the computer: Sleep (nothing happens until Ronin wakes) at the top of
// Settings, and the Autopilot tab (Ronin works through your tasks while you're away). Today shows
// where both stand with R.away.statusHtml and the "While Autopilot was on" report.
R.away = (() => {
  const { esc } = R;
  let ap = null;        // get_autopilot: { status, autopilot, startAtSignIn, me, report, sleep }
  let sl = null;        // get_sleep: { status, sleep, autopilotOn, working }
  let form = null;      // the Autopilot form as edited (null: not started)
  let editing = false;  // Autopilot is on and its settings are being changed
  let limits = false;   // the form's limits are unfolded
  let offAsk = false;   // "Turn off" pressed: finish the current task, or stop it?
  let soFar = true;     // the "so far" list is unfolded
  let sleepOpen = false;
  let sleepForm = null;

  // ---- words and times ------------------------------------------------------------------------
  const pad = (n) => String(n).padStart(2, '0');
  const isoDay = (d) => d.getFullYear() + '-' + pad(d.getMonth() + 1) + '-' + pad(d.getDate());
  const hhmm = (d) => pad(d.getHours()) + ':' + pad(d.getMinutes());
  const sameDay = (a, b) => isoDay(a) === isoDay(b);
  function when(s) {
    if (!s) return '';
    const d = new Date(s);
    const now = new Date();
    const time = d.toLocaleTimeString([], { hour: '2-digit', minute: '2-digit' });
    if (sameDay(d, now)) return 'today ' + time;
    if (sameDay(d, new Date(now.getTime() + 864e5))) return 'tomorrow ' + time;
    return d.toLocaleDateString([], { weekday: 'short', day: 'numeric', month: 'short' }) + ' ' + time;
  }
  const money = (n) => '$' + Number(n || 0).toFixed(2);
  const EVERY = [[15, '15 min'], [30, '30 min'], [60, '1 hour'], [120, '2 hours'], [180, '3 hours']];
  function everyText(m) { const e = EVERY.find(([v]) => v === m); return e ? e[1] : m >= 60 && m % 60 === 0 ? (m / 60) + ' hours' : m + ' min'; }
  function hoursText(s) {
    const h = s.hours ? s.hours.from + ' to ' + s.hours.to : 'around the clock';
    return s.weekdays_only ? h + ', Monday to Friday' : h;
  }
  const asleep = () => !!((sl && sl.sleep && sl.sleep.asleep) || (ap && ap.sleep && ap.sleep.asleep));
  const sleepInfo = () => (sl && sl.sleep) || (ap && ap.sleep) || null;

  // ---- the report ------------------------------------------------------------------------------
  function itemLine(i, done) {
    const pr = i.pr_url ? ' <a href="#" data-url="' + esc(i.pr_url) + '">Open the draft</a>' : '';
    const why = done ? '' : ' <span class="muted">· ' + esc(i.error || ({ blocked: 'needs a hand', paused: 'paused', failed: 'didn’t finish', cancelled: 'stopped' }[i.state] || i.state)) + '</span>';
    return '<li>' + esc(i.task_key) + ' ' + esc(i.title) + why + pr + '</li>';
  }

  // Done (with the draft), stopped for a person, still finishing, and left alone (with why).
  function reportLists(r, on) {
    let h = '';
    if (r.done.length) h += '<h3>Ready for review · ' + r.done.length + '</h3><ul class="aplist">' + r.done.map((i) => itemLine(i, true)).join('') + '</ul>';
    if (r.stopped.length) h += '<h3>Needs you · ' + r.stopped.length + '</h3><ul class="aplist">' + r.stopped.map((i) => itemLine(i, false)).join('') + '</ul>';
    if (r.running && !on) h += '<h3>Still finishing</h3><ul class="aplist"><li>' + esc(r.running.task_key) + ' ' + esc(r.running.title) + ' <span class="muted">· it goes to your reviewer when done</span></li></ul>';
    if (r.skipped.length) h += '<h3>Left alone · ' + r.skipped.length + '</h3><ul class="aplist">' + r.skipped.map((k) => '<li>' + esc(k.task_key) + ' <span class="muted">· ' + esc(k.why) + '</span></li>').join('') + '</ul>';
    if (!h) h = '<p class="small muted">' + (r.running ? 'Nothing finished yet.' : 'No tasks were picked up.') + '</p>';
    return h;
  }

  function reportHtml(r) {
    const n = r.done.length;
    return '<section class="panel apreport" aria-label="While Autopilot was on"><div class="row"><div><h2>WHILE AUTOPILOT WAS ON' + (r.since ? ' · SINCE ' + esc(when(r.since)).toUpperCase() : '') + '</h2>' +
      '<p class="headline">' + (n ? R.plural(n, 'draft', 'drafts') + ' ready for your review.' : 'Nothing finished.') + ' <span class="muted small">Cost ' + money(r.cost_usd) + '</span></p></div>' +
      '<button class="ghost" data-act="ap-dismiss">Dismiss</button></div>' + reportLists(r, false) +
      (n ? '<p class="small muted">Each is a draft: look it over in Reviewer view, then mark it ready on the code host.</p>' : '') + '</section>';
  }

  // ---- Today: one line each for Sleep and Autopilot ---------------------------------------------
  function statusHtml(view) {
    let h = '';
    const s = view.sleep;
    const a = view.autopilot;
    if (s && s.asleep) {
      h += '<a class="awayline asleep" href="#settings/autopilot" role="status"><b>Ronin is asleep</b> ' + esc(s.until ? 'until ' + when(s.until) : 'until you wake it') +
        ' · nothing starts until then' + (a && a.on ? ', Autopilot included' : '') + ' · <u>Settings</u></a>';
    }
    if (a && a.on) {
      h += '<a class="awayline' + (a.paused ? ' paused' : '') + '" href="#settings/autopilot" role="status"><b>' + (a.paused ? 'Autopilot paused' : 'Autopilot on') + '</b> ' + esc(a.doing) +
        ' · ' + a.today_tasks + ' of ' + a.settings.max_tasks_per_day + ' today · <u>Settings</u></a>';
    } else if (view.autopilotReport) {
      h += reportHtml(view.autopilotReport);
    }
    return h;
  }

  // ---- Sleep: the switch at the top of Settings ---------------------------------------------------
  function sleepDefaults() {
    const now = new Date();
    sleepForm = { wake: now.getHours() < 9 ? 'today' : 'tomorrow', date: isoDay(new Date(now.getTime() + 2 * 864e5)), time: '09:00', stop: false };
  }

  function sleepHtml() {
    if (!sl) return '';
    const busy = R.busy ? ' disabled' : '';
    const sw = (on, disabled) => '<label class="switch"><input type="checkbox" data-act="sleep-toggle" aria-label="Sleep"' + (on ? ' checked' : '') + (disabled || R.busy ? ' disabled' : '') + '><span></span></label>';
    if (sl.status !== 'live') {
      const why = sl.status === 'too_old' ? 'This copy of Ronin is too old for sleep. Update Ronin.' : 'Sleep needs Ronin running.';
      return '<section class="sleepbar">' + sw(false, true) + '<div><b>Sleep</b><span class="muted small">' + esc(why) + '</span></div></section>';
    }
    const s = sl.sleep || {};
    if (s.asleep) {
      return '<section class="sleepbar asleep" role="status">' + sw(true) + '<div><b>Ronin is asleep ' + esc(s.until ? 'until ' + when(s.until) : 'until you wake it') + '</b>' +
        '<span class="small">Since ' + esc(when(s.since)) + '. Nothing starts: queued and planned tasks wait' + (sl.autopilotOn ? ', and so does Autopilot' : '') + '. Tasks you start now begin when it wakes.</span></div>' +
        '<button class="outline" data-act="wake"' + busy + '>Wake up now</button></section>';
    }
    let h = '<section class="sleepbar">' + sw(false) + '<div><b>Sleep</b><span class="muted small">Done for the day? Put Ronin to sleep and nothing happens until it wakes: no tasks start, nothing is checked.</span></div></section>';
    if (sleepOpen) {
      const f = sleepForm;
      const pick = (v, label) => '<button type="button" class="time' + (f.wake === v ? ' on' : '') + '" data-act="sleep-wake" data-v="' + v + '" aria-pressed="' + (f.wake === v) + '">' + label + '</button>';
      h += '<div class="times sleepform" role="group" aria-label="Put Ronin to sleep"><div class="times-row"><b>Wake up</b>' + pick('tomorrow', 'Tomorrow') + pick('today', 'Today') +
        '<label class="small' + (f.wake === 'date' ? ' on' : '') + '">or on <input id="sl-date" type="date" min="' + isoDay(new Date()) + '" value="' + esc(f.date) + '"></label>' +
        (f.wake === 'never' ? '' : '<label class="small">at <input id="sl-time" type="time" value="' + esc(f.time) + '"></label>') + pick('never', 'Until I wake it') + '</div>';
      if (sl.working) {
        const stop = (v, label) => '<button type="button" class="time' + (f.stop === v ? ' on' : '') + '" data-act="sleep-stop" data-v="' + (v ? '1' : '') + '" aria-pressed="' + (f.stop === v) + '">' + label + '</button>';
        h += '<div class="times-row"><b>Working now</b>' + stop(false, 'Let it finish first') + stop(true, 'Stop it now') +
          '<span class="small muted">' + (f.stop ? 'It goes back to the queue with its work saved, and carries on after waking.' : 'Ronin finishes the task it’s on, then sleeps.') + '</span></div>';
      }
      if (sl.autopilotOn) h += '<div class="times-row"><span class="small">Autopilot is on. It waits while Ronin sleeps and carries on when it wakes.</span></div>';
      h += '<div class="times-row"><button type="button" class="primary small-btn" data-act="sleep-go"' + busy + '>Put Ronin to sleep</button><button type="button" class="ghost" data-act="sleep-close">Cancel</button></div></div>';
    }
    return h;
  }

  // ---- Autopilot: the Settings tab --------------------------------------------------------------
  function formFrom(a) {
    const s = (a && a.settings) || {};
    const until = s.until ? new Date(s.until) : null;
    const week = new Date(Date.now() + 7 * 864e5);
    form = {
      every: s.every_mins || 30, other: '',
      untilOn: !!until, untilDay: isoDay(until || week), untilTime: until ? hhmm(until) : '18:00',
      hoursOn: !!s.hours, from: s.hours ? s.hours.from : '08:00', to: s.hours ? s.hours.to : '20:00', weekdays: !!s.weekdays_only,
      tasks: s.max_tasks_per_day || 8, cost: s.max_cost_per_day_usd || 20, label: s.only_label || '',
      // Ticked the first time; afterwards as it is now.
      signIn: !!(ap && ap.startAtSignIn) || !s.assignee,
    };
  }

  function formHtml(on) {
    const busy = R.busy ? ' disabled' : '';
    const f = form;
    const pick = (sel, act, v, label) => '<button type="button" class="time' + (sel ? ' on' : '') + '" data-act="' + act + '" data-v="' + v + '" aria-pressed="' + sel + '">' + label + '</button>';
    const custom = !EVERY.some(([v]) => v === f.every);
    let h = '<div class="times apform" role="group" aria-label="Autopilot settings">';
    h += '<div class="times-row"><b>Check every</b>' + EVERY.map(([v, l]) => pick(f.every === v, 'ap-every', v, l)).join('') +
      '<label class="small' + (custom ? ' on' : '') + '">or <input id="ap-other" type="number" min="15" max="720" step="5" value="' + esc(custom ? f.every : f.other) + '" placeholder="min" aria-label="Minutes between checks"> min</label>' +
      '<span class="small muted">and right after each task.</span></div>';
    h += '<div class="times-row"><b>Work</b>' + pick(!f.hoursOn, 'ap-hours', '', 'Around the clock') + pick(f.hoursOn, 'ap-hours', '1', 'Only between') +
      (f.hoursOn ? '<input id="ap-from" type="time" value="' + esc(f.from) + '" aria-label="From"><span class="small">and</span><input id="ap-to" type="time" value="' + esc(f.to) + '" aria-label="To">' : '') +
      '<label class="check small"><input type="checkbox" id="ap-weekdays"' + (f.weekdays ? ' checked' : '') + '> Monday to Friday only</label></div>';
    if (f.hoursOn || f.weekdays) h += '<div class="times-row"><span class="small muted">Outside these hours no new task starts; one already started finishes.</span></div>';
    h += '<div class="times-row"><b>Keep going</b>' + pick(!f.untilOn, 'ap-until', '', 'Until I turn it off') + pick(f.untilOn, 'ap-until', '1', 'Until a date') +
      (f.untilOn ? '<input id="ap-day" type="date" min="' + isoDay(new Date()) + '" value="' + esc(f.untilDay) + '" aria-label="Last day"><input id="ap-time" type="time" value="' + esc(f.untilTime) + '" aria-label="Turn off at">' : '') + '</div>';
    h += '<div class="times-row"><label class="check"><input type="checkbox" id="ap-signin"' + (f.signIn ? ' checked' : '') + '> Start Ronin when I sign in to Windows</label>' +
      '<span class="small muted">so Autopilot carries on after a restart.</span></div>';
    h += '<div class="times-row"><button type="button" class="link small" data-act="ap-limits" aria-expanded="' + limits + '">Limits: ' + f.tasks + ' tasks a day, ' + money(f.cost) + ' a day' + (f.label ? ', only “' + esc(f.label) + '”' : '') + ' · ' + (limits ? 'hide' : 'change') + '</button></div>';
    if (limits) {
      h += '<div class="times-row aplimits"><label class="small">Tasks a day <input id="ap-tasks" type="number" min="1" max="50" value="' + esc(f.tasks) + '"></label>' +
        '<label class="small">Cost a day, $ <input id="ap-cost" type="number" min="1" max="1000" step="1" value="' + esc(f.cost) + '"></label>' +
        '<label class="small">Only tasks labelled <input id="ap-label" type="text" value="' + esc(f.label) + '" placeholder="any label" spellcheck="false"></label>' +
        '<span class="small muted">Each task gets 2 tries. Tasks labelled <code>ronin-skip</code> are always left alone. After 3 failures in a row Autopilot pauses.</span></div>';
    }
    h += '<div class="times-row"><button type="button" class="primary small-btn" data-act="ap-on"' + busy + '>' + (on ? 'Save changes' : 'Turn on Autopilot') + '</button>' +
      (on ? '<button type="button" class="ghost" data-act="ap-edit-close">Cancel</button>' : '') +
      '<span class="small muted">Ronin keeps the computer awake while Autopilot is on. A closed laptop lid still sleeps unless Windows is set to do nothing when the lid closes.</span></div>';
    return h + '</div>';
  }

  function onHtml(a) {
    const s = a.settings;
    const busy = R.busy ? ' disabled' : '';
    const paused = !!a.paused;
    const r = a.report;
    let h = '<section class="auto on' + (paused ? ' paused' : '') + '" role="status" aria-label="Autopilot">' +
      '<div class="auto-body"><span class="label">' + (paused ? 'AUTOPILOT IS PAUSED' : 'AUTOPILOT IS ON') + (a.since ? ' · SINCE ' + esc(when(a.since)).toUpperCase() : '') + (a.by ? ' · BY ' + esc(a.by).toUpperCase() : '') + '</span>' +
      '<strong>' + esc(a.doing) + '</strong>' +
      '<span class="meta">' + a.today_tasks + ' of ' + s.max_tasks_per_day + ' tasks today · ' + money(a.today_cost_usd) + ' of ' + money(s.max_cost_per_day_usd) +
      ' · checks every ' + esc(everyText(s.every_mins)) + ' and after each task · works ' + esc(hoursText(s)) + (s.until ? ' · until ' + esc(when(s.until)) : ' · until turned off') + '</span></div>';
    if (offAsk) {
      h += '<div class="actions">' + (r.running
        ? '<button class="outline" data-act="ap-off-finish"' + busy + '>Let it finish ' + esc(r.running.task_key) + '</button><button class="ghost danger" data-act="ap-off-stop"' + busy + '>Stop it now</button>'
        : '<button class="outline" data-act="ap-off-finish"' + busy + '>Turn off</button>') +
        '<button class="ghost" data-act="ap-off-cancel">Keep it on</button></div>';
    } else {
      h += '<div class="actions">' + (paused ? '<button class="outline" data-act="ap-resume"' + busy + '>Carry on</button>' : '') +
        (editing ? '' : '<button class="ghost" data-act="ap-edit">Change settings</button>') +
        '<button class="' + (paused ? 'ghost' : 'outline') + '" data-act="ap-off"' + busy + '>Turn off</button></div>';
    }
    const total = r.done.length + r.stopped.length + r.skipped.length + (r.running ? 1 : 0);
    if (total) {
      h += '<div class="sofar"><button class="link small" data-act="ap-sofar" aria-expanded="' + soFar + '">So far: ' + r.done.length + ' ready for review, ' + r.stopped.length + ' need you, ' + r.skipped.length + ' left alone · ' + money(r.cost_usd) + '</button>' +
        (soFar ? reportLists(r, true) : '') + '</div>';
    }
    return h + '</section>';
  }

  function autopilotHtml() {
    if (!ap) return '<div class="skeleton"></div>';
    const a = ap.autopilot;
    let h = '<p class="muted small apintro">Away for a day or a week? Autopilot works through the tasks assigned to you, one after another, and leaves each one as a draft for your review. Nothing is merged without you. Turn it off when you’re back to see what it did.</p>';
    if (ap.status === 'sample') h += '<p class="note">Autopilot needs Ronin running. It starts when Ronin is installed and set up.</p>';
    else if (ap.status === 'too_old') h += '<p class="note warn">This copy of Ronin is too old for Autopilot. Update Ronin.</p>';
    else if (ap.status === 'starting') h += '<p class="note">Ronin is starting…</p>';
    if (!ap.me) h += '<p class="note warn">Put your name in the trackers in <a href="#settings/you">You</a> first, so Autopilot takes only the tasks assigned to you.</p>';
    else h += '<p class="small muted">Takes tasks assigned to <b>' + esc(ap.me) + '</b>.</p>';
    if (asleep()) {
      const s = sleepInfo();
      h += '<p class="note">Ronin is asleep ' + esc(s.until ? 'until ' + when(s.until) : 'until you wake it') + '. Autopilot waits and ' + (a && a.on ? 'carries on' : 'starts') + ' when it wakes. <button class="link" data-act="wake">Wake Ronin now</button></p>';
    }
    if (a && a.on) {
      h += onHtml(a);
      if (editing) h += formHtml(true);
      return h;
    }
    if (ap.report) h += reportHtml(ap.report);
    if (!form) formFrom(a);
    return h + '<section class="auto" aria-label="Turn on Autopilot">' + formHtml(false) + '</section>';
  }

  // ---- loading and acting -----------------------------------------------------------------------
  async function load() {
    const [a, s] = await Promise.all([R.call('get_autopilot', {}, true), R.call('get_sleep', {}, true)]);
    if (a) ap = a;
    if (s) sl = s;
    R.draw();
  }

  function read(e) {
    const t = e.target;
    if (!t || !t.id) return;
    if (t.id.startsWith('sl-') && sleepForm) {
      if (t.id === 'sl-date' && t.value) { sleepForm.date = t.value; sleepForm.wake = 'date'; }
      if (t.id === 'sl-time') sleepForm.time = t.value;
      return;
    }
    if (!t.id.startsWith('ap-') || !form) return;
    const v = t.value;
    switch (t.id) {
      case 'ap-other': form.other = v; if (Number(v) >= 15) form.every = Number(v); break;
      case 'ap-day': form.untilDay = v; break;
      case 'ap-time': form.untilTime = v; break;
      case 'ap-from': form.from = v; break;
      case 'ap-to': form.to = v; break;
      case 'ap-weekdays': form.weekdays = t.checked; break;
      case 'ap-signin': form.signIn = t.checked; break;
      case 'ap-tasks': form.tasks = Number(v) || form.tasks; break;
      case 'ap-cost': form.cost = Number(v) || form.cost; break;
      case 'ap-label': form.label = v.trim(); break;
      default:
    }
  }
  document.addEventListener('input', read);
  document.addEventListener('change', (e) => {
    read(e);
    if (e.target && ['ap-other', 'ap-tasks', 'ap-cost', 'ap-label', 'ap-weekdays', 'sl-date'].includes(e.target.id)) R.draw();
  });

  async function setAutopilot(args) {
    const done = await R.call('set_autopilot', args);
    if (!done) return;
    ap = done;
    offAsk = false; editing = false; form = null;
    if (args.on) R.toast(args.settings && Object.keys(args.settings).length ? 'Autopilot is on.' : 'Autopilot carries on.');
    else R.toast('Autopilot is off. Ronin works only on what you start.');
    R.draw();
  }

  function turnOn() {
    const f = form;
    if (f.every < 15 || f.every > 720) { R.toast('Check between every 15 minutes and every 12 hours.'); return; }
    if (f.untilOn && !f.untilDay) { R.toast('Pick the last day, or choose “Until I turn it off”.'); return; }
    if (f.hoursOn && (!f.from || !f.to || f.from === f.to)) { R.toast('Pick two different times for its working hours.'); return; }
    setAutopilot({
      on: true,
      settings: {
        everyMins: f.every, untilDay: f.untilOn ? f.untilDay : null, untilTime: f.untilOn ? f.untilTime : null,
        hours: f.hoursOn ? f.from + '-' + f.to : '', weekdaysOnly: f.weekdays,
        maxTasksPerDay: f.tasks, maxCostPerDayUsd: f.cost, onlyLabel: f.label,
      },
      stopCurrent: null, startAtSignIn: f.signIn,
    });
  }

  async function setSleep(args, said) {
    const done = await R.call('set_sleep', args);
    if (!done) return;
    sl = done;
    sleepOpen = false;
    if (ap) ap.sleep = done.sleep;
    R.toast(said(done));
    R.draw();
  }

  function goToSleep() {
    const f = sleepForm;
    const day = f.wake === 'never' ? null : f.wake === 'date' ? f.date : f.wake;
    if (f.wake === 'today' && f.time <= hhmm(new Date())) { R.toast('That time has already passed today. Pick tomorrow or a later time.'); return; }
    if (f.wake === 'date' && !f.date) { R.toast('Pick a day to wake up.'); return; }
    setSleep({ asleep: true, day, time: f.time, stopCurrent: !!(sl.working && f.stop) },
      (d) => 'Ronin is asleep ' + (d.sleep && d.sleep.until ? 'until ' + when(d.sleep.until) : 'until you wake it') + '.');
  }

  // Returns true when the action was one of these.
  function act(act, b) {
    if (act === 'sleep-toggle') {
      if (asleep()) { setSleep({ asleep: false, day: null, time: null, stopCurrent: null }, () => 'Ronin is awake.'); return true; }
      if (!sleepOpen) { sleepDefaults(); sleepOpen = true; } else sleepOpen = false;
    }
    else if (act === 'wake') { setSleep({ asleep: false, day: null, time: null, stopCurrent: null }, () => 'Ronin is awake.'); return true; }
    else if (act === 'sleep-wake') sleepForm.wake = b.dataset.v;
    else if (act === 'sleep-stop') sleepForm.stop = !!b.dataset.v;
    else if (act === 'sleep-close') sleepOpen = false;
    else if (act === 'sleep-go') { goToSleep(); return true; }
    else if (!act.startsWith('ap-')) return false;
    else if (act === 'ap-every') { form.every = Number(b.dataset.v); form.other = ''; }
    else if (act === 'ap-until') form.untilOn = !!b.dataset.v;
    else if (act === 'ap-hours') form.hoursOn = !!b.dataset.v;
    else if (act === 'ap-limits') limits = !limits;
    else if (act === 'ap-sofar') soFar = !soFar;
    else if (act === 'ap-on') { turnOn(); return true; }
    else if (act === 'ap-edit') { formFrom(ap.autopilot); editing = true; }
    else if (act === 'ap-edit-close') { editing = false; form = null; }
    else if (act === 'ap-resume') { setAutopilot({ on: true, settings: {}, stopCurrent: null, startAtSignIn: null }); return true; }
    else if (act === 'ap-off') offAsk = true;
    else if (act === 'ap-off-cancel') offAsk = false;
    else if (act === 'ap-off-finish' || act === 'ap-off-stop') { setAutopilot({ on: false, settings: null, stopCurrent: act === 'ap-off-stop', startAtSignIn: null }); return true; }
    else if (act === 'ap-dismiss') { R.call('dismiss_autopilot_report', {}, true); if (ap) ap.report = null; }
    else return false;
    R.draw();
    return true;
  }

  // Keep Settings current as Ronin works (and when it wakes by itself).
  R.onChange(() => { if (location.hash.startsWith('#settings')) load(); });

  return {
    load, act, sleepHtml, autopilotHtml, statusHtml, reportHtml, when,
    get asleep() { return asleep(); },
  };
})();
