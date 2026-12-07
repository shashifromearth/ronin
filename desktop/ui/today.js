// Today: the operator's morning screen (`get_today`). Start tasks, plan them for later, post
// Ronin's replies, and see what is with the reviewer.
{
  const { esc } = R;
  let view = null;
  let timesFor = null;   // the card ("key") or stuck task ("retry:key") whose "Start later" row is open
  let waitOpen = false;

  async function run(cmd, args) {
    const next = await R.call(cmd, args);
    if (next) view = next;
    R.draw();
  }

  const item = (c) => ({ key: c.key, tracker: c.tracker, mode: c.mode, title: c.title });
  const cardByKey = (k) => view && view.today && view.today.tasks.find((c) => c.key === k);
  const stuckByKey = (k) => view && view.today && view.today.needsYou.find((n) => n.kind === 'stuck' && n.key === k);
  function openTimes(key) { timesFor = key; R.laterOpen(); R.draw(); }

  function headline(t) {
    const n = t.tasks.length;
    if (t.working.length) {
      const queued = t.tasks.filter((c) => c.state === 'queued').length;
      return 'Ronin is on it.' + (queued ? ' ' + queued + ' more in line.' : '');
    }
    if (!n) return view.greeting + ' Nothing to do yet.';
    const projects = t.projects > 1 ? ' in ' + t.projects + ' projects' : '';
    return view.greeting + ' ' + n + (n === 1 ? ' task' : ' tasks') + projects + ' today.';
  }

  function needHtml(n) {
    const busy = R.busy ? ' disabled' : '';
    if (n.kind === 'reply') {
      return '<section class="need" aria-label="Needs you">' +
        '<p class="label">NEEDS YOU · ' + esc(n.shortKey) + ' · Ronin wrote a reply</p>' +
        '<p style="margin:0;font-weight:600">' + esc(n.title) + '</p>' +
        '<blockquote>' + esc(n.body) + '</blockquote>' +
        '<div class="actions"><button class="amber" data-act="post" data-id="' + esc(n.draftId) + '"' + busy + '>Post this reply</button>' +
        '<span class="small" style="color:var(--amber-t)">It goes to ' + esc(n.place) + ' under your name, exactly as written.</span></div></section>';
    }
    return '<section class="need" aria-label="Ronin needs a hand">' +
      '<p class="label">RONIN NEEDS A HAND · ' + esc(n.shortKey) + '</p>' +
      '<p style="margin:0;font-weight:600">' + esc(n.title) + '</p>' +
      '<p style="margin:0">' + esc(n.why) + '</p>' +
      '<div class="actions"><button class="amber" data-act="retry" data-run="' + esc(n.runId) + '" data-retry="' + (n.retry ? '1' : '') + '" data-key="' + esc(n.key) + '" data-tracker="' + esc(n.tracker) + '" data-mode="' + esc(n.mode) + '" data-title="' + esc(n.title) + '"' + busy + '>Try again</button>' +
      (timesFor === 'retry:' + n.key ? '' : '<button class="ghost" data-act="times" data-key="retry:' + esc(n.key) + '">Try again later</button>') +
      '<a class="ghost-link" href="' + R.link('task', n.tracker, n.key) + '">See what happened</a></div>' +
      (timesFor === 'retry:' + n.key ? R.laterHtml({ key: 'retry:' + n.key, what: 'Try again' }) : '') + '</section>';
  }

  function workingHtml(w) {
    let dots = '';
    for (let i = 0; i < 6; i++) dots += '<span class="dot ' + (i < w.step ? 'done' : i === w.step ? 'now' : '') + '"></span>';
    const mins = w.minutes ? ' · ' + w.minutes + ' min so far' : '';
    return '<a class="working" role="status" href="' + R.link('task', w.tracker, w.key) + '"><span><span class="label">RONIN IS WORKING · ' + esc(w.shortKey) + '</span>' +
      '<strong>' + esc(w.title) + '</strong><span class="meta">' + esc(w.stepLabel) + ' · step ' + (w.step + 1) + ' of 6' + mins + ' · <u>see what it’s doing</u></span></span>' +
      '<span class="dots" aria-label="Step ' + (w.step + 1) + ' of 6: ' + esc(R.steps[w.step]) + '">' + dots + '</span></a>';
  }

  function cardHtml(c) {
    const project = c.project ? '<span class="chip proj">' + esc(c.project) + '</span>' : '<span class="chip unknown">Project not known</span>';
    const k = esc(c.key);
    const busy = R.busy ? ' disabled' : '';
    let right = '';
    if (c.state === 'queued') {
      right = '<a class="pill next" href="' + R.link('task', c.tracker, c.key) + '">Next in line</a>';
    } else if (c.state === 'scheduled' && timesFor !== c.key) {
      right = '<div class="actions"><span class="pill at">Starts ' + esc(/^\d/.test(c.at) ? 'at ' + c.at : c.at) + '</span><button class="ghost" data-act="times" data-key="' + k + '">Change</button></div>';
    } else if (c.project && timesFor !== c.key) {
      right = '<div class="actions"><button class="ghost" data-act="times" data-key="' + k + '">Start later</button>' +
        '<button class="outline" data-act="start" data-key="' + k + '"' + busy + '>Start</button></div>';
    }
    let extra = '';
    if (timesFor === c.key) extra = R.laterHtml({ key: c.key, scheduled: c.state === 'scheduled' });
    if (!c.project) {
      extra += '<p class="ask"><strong>Which project is this for?</strong> ' + esc(c.source) + ' doesn’t say, so Ronin won’t guess. Ask your reviewer to link this board to a project; choosing it here comes next.</p>';
    }
    return '<article class="card"><div class="body"><div class="chips"><span class="chip">' + esc(c.job) + '</span>' + project +
      '<span class="meta">' + esc(c.shortKey) + ' · ' + esc(c.source) + '</span></div>' +
      '<h3><a class="plain" href="' + R.link('task', c.tracker, c.key) + '">' + esc(c.title) + '</a></h3>' + (c.plain ? '<p>' + esc(c.plain) + '</p>' : '') + '</div>' + right + extra + '</article>';
  }

  function render() {
    if (!view) return '<p class="date">&nbsp;</p><h1>Starting Ronin…</h1><div class="skeleton"></div><div class="skeleton"></div>';
    const t = view.today;
    let h = '';
    if (view.note) h += '<p class="note' + (view.status === 'sample' ? '' : ' warn') + '" role="status">' + esc(view.note) + '</p>';
    if (!t) return h + '<p class="date">' + esc(view.date) + '</p><h1>Starting Ronin…</h1><div class="skeleton"></div><div class="skeleton"></div>';
    const busy = R.busy ? ' disabled' : '';
    const startable = t.tasks.filter((c) => c.state === 'ready' && c.project);
    const scheduled = t.tasks.filter((c) => c.state === 'scheduled');
    const inLine = t.tasks.filter((c) => c.state !== 'scheduled');
    h += '<header class="top"><div><p class="date">' + esc(view.date) + '</p><h1>' + esc(headline(t)) + '</h1></div>';
    if (startable.length) {
      h += '<div class="go"><button class="primary" data-act="start-all"' + busy + '>' +
        (startable.length > 1 ? 'Let Ronin do all ' + startable.length : 'Let Ronin do it') + '</button>' +
        '<span class="small muted">One at a time per project, or <button class="link" data-act="spread">spread them over the day</button></span></div>';
    }
    h += '</header>';
    if (view.nextStart) {
      h += '<p class="small muted daily-next">Next daily start: ' + esc(view.nextStart) + ' · <a href="#settings/schedule">change</a></p>';
    }
    h += R.away.statusHtml(view);
    t.needsYou.forEach((n) => { h += needHtml(n); });
    t.working.forEach((w) => { h += workingHtml(w); });
    h += '<section class="section" aria-label="Your tasks"><div class="row"><h2>' + (t.working.length ? 'IN LINE AND READY' : 'ASSIGNED TO YOU') + '</h2>' +
      '<button class="link small" data-act="refresh"' + (view.fetching || R.busy ? ' disabled' : '') + '>' + (view.fetching ? 'Checking for new tasks…' : 'Check for new tasks') + '</button></div>';
    if (!inLine.length) {
      h += '<div class="empty"><strong>' + (scheduled.length ? 'Nothing else for now.' : 'You’re all caught up.') + '</strong>' +
        '<span class="muted">New tasks show up here when they’re assigned to you.</span>' +
        (view.nextStart ? '' : '<span class="small muted hint">Want Ronin to pick up the next task by itself? Set <a href="#settings/schedule">daily start times</a>, like 11:00, 13:00 and 15:00. Going away? Turn on <a href="#settings/autopilot">Autopilot</a>.</span>') + '</div>';
    }
    inLine.forEach((c) => { h += cardHtml(c); });
    h += '</section>';
    if (scheduled.length) {
      h += '<section class="section" aria-label="Planned"><div class="row"><h2>PLANNED</h2><span class="small muted">Ronin starts each at its time. Keep the computer on.</span></div>';
      scheduled.forEach((c) => { h += cardHtml(c); });
      h += '</section>';
    }
    if (t.waiting.length) {
      h += '<section class="fold" aria-label="With your reviewer"><button data-act="fold" aria-expanded="' + waitOpen + '"><span>With your reviewer · ' + t.waiting.length +
        (t.waiting.length === 1 ? ' task' : ' tasks') + ' · nothing for you to do</span><span class="muted">' + (waitOpen ? 'Hide' : 'Show') + '</span></button>';
      if (waitOpen) {
        h += '<ul>' + t.waiting.map((w) => '<li><a class="plain" href="' + R.link('task', w.tracker, w.key) + '">' + esc(w.shortKey) + ' ' + esc(w.title) + '</a> <span class="muted">· sent ' + esc(w.since) + '</span></li>').join('') + '</ul>';
      }
      h += '</section>';
    }
    h += '<footer class="foot">' + (view.sleep && view.sleep.asleep
      ? 'Ronin is asleep: tasks you start now begin when it wakes. Every change goes to your reviewer before it can be used.'
      : view.autopilot && view.autopilot.on
      ? 'Autopilot picks up the tasks assigned to you, one at a time; every change goes to your reviewer as a draft before it can be used.'
      : 'Ronin only works on tasks you start (or Autopilot picks), and every change goes to your reviewer before it can be used.') +
      ' Closing this window keeps Ronin running in the tray.</footer>';
    return h;
  }

  function counts() {
    if (!view || !view.today) return;
    R.badge('nav-count', view.today.needsYou.length);
    R.badge('nav-review', view.today.waiting.length);
    const side = document.getElementById('side-auto');
    if (side) {
      const a = view.autopilot;
      const s = view.sleep;
      const sleeping = !!(s && s.asleep);
      side.hidden = !(sleeping || (a && a.on));
      side.textContent = sleeping ? 'Asleep' + (s.until ? ' until ' + R.away.when(s.until) : '') : a && a.paused ? 'Autopilot paused' : 'Autopilot on';
      side.classList.toggle('paused', !sleeping && !!(a && a.paused));
      side.classList.toggle('asleep', sleeping);
      side.href = '#settings/autopilot';
    }
  }

  R.screen('today', {
    seed(v) { view = v; counts(); },
    render,
    act(act, b) {
      const c = b.dataset.key ? cardByKey(b.dataset.key) : null;
      const later = () => { if (view.sleep && view.sleep.asleep) R.toast('Queued. Ronin is asleep, so it starts when Ronin wakes' + (view.sleep.until ? ' (' + R.away.when(view.sleep.until) + ')' : '') + '.'); };
      if (act === 'ap-dismiss') { R.call('dismiss_autopilot_report', {}, true); view.autopilotReport = null; R.draw(); }
      else if (act === 'start' && c) { later(); run('start', { item: item(c) }); }
      else if (act === 'start-all') { later(); run('start_all', { items: view.today.tasks.filter((x) => x.state === 'ready' && x.project).map(item) }); }
      else if (act === 'spread') run('spread', { items: view.today.tasks.filter((x) => x.state === 'ready' && x.project).map(item) });
      else if (R.laterAct(act, b)) { /* the day picked */ }
      else if (act === 'times') openTimes(b.dataset.key);
      else if (act === 'close-times') { timesFor = null; R.draw(); }
      else if (act === 'plan' || act === 'plan-other') {
        const at = act === 'plan' ? b.dataset.at : document.getElementById('t-other').value;
        const day = R.laterDay();
        if (!day) { R.toast('Pick a day first.'); return; }
        const key = b.dataset.key || '';
        if (key.startsWith('retry:')) {
          const n = stuckByKey(key.slice(6));
          if (n) { timesFor = null; run('plan', { item: item(n), at, day, runId: null }); }
        } else if (c) { timesFor = null; run('plan', { item: item(c), at, day, runId: c.runId || null }); }
      }
      else if (act === 'start-now' && c) { timesFor = null; run('start_now', { item: item(c), runId: c.runId || null }); }
      else if (act === 'unplan' && c) { timesFor = null; run('unplan', { key: c.key, tracker: c.tracker, runId: c.runId || null }); }
      else if (act === 'post') run('post_reply', { draftId: b.dataset.id });
      else if (act === 'retry') run('try_again', { runId: b.dataset.run, retry: !!b.dataset.retry, item: { key: b.dataset.key, tracker: b.dataset.tracker, mode: b.dataset.mode, title: b.dataset.title } });
      else if (act === 'refresh') run('refresh');
      else if (act === 'fold') { waitOpen = !waitOpen; R.draw(); }
    },
    // Skip while a time is being picked, so the row isn't redrawn under the cursor.
    async tick() {
      if (timesFor) return;
      try {
        const next = await R.invoke('get_today');
        if (next.status === 'setup') { R.go('#setup'); return; }
        const same = JSON.stringify(next) === JSON.stringify(view);
        view = next;
        counts();
        if (!same) R.draw();
      } catch (e) { /* the next tick tries again */ }
    },
  });

  // Keep the sidebar's counts current on every screen (Today keeps them itself).
  R.onChange(async () => {
    if (!R.invoke || location.hash.startsWith('#today') || !location.hash) return;
    try { view = await R.invoke('get_today'); counts(); } catch (e) { /* later */ }
  });
}
