// History: every task Ronin worked on, and one task's timeline. Filter pills (Everything,
// Changes, Checks, People, What <agent> did), technical detail on request, the audit log's own
// check, and Copy as text for a ticket or an email.
{
  const { esc } = R;
  let rows = null;
  let timeline = null;
  let loadedFor = '';
  let q = '';
  let outcome = '';
  let pill = 'all';
  let technical = false;
  let audit = null;
  let searchTimer = null;

  const outcomes = [
    ['', 'Every outcome'], ['pr_open', 'With the reviewer'], ['merged', 'Merged'], ['reported', 'Answered'],
    ['blocked', 'Needs a person'], ['failed', 'Didn’t finish'], ['cancelled', 'Stopped'], ['running', 'Working'],
  ];

  async function loadRows() {
    const next = await R.call('get_history', { q, outcome }, true);
    if (next) rows = next;
    R.draw();
  }

  async function loadTimeline(tracker, key) {
    if (!key) { timeline = null; loadedFor = ''; R.draw(); return; }
    const next = await R.call('get_timeline', { key, tracker }, true);
    if (next) { timeline = next; loadedFor = tracker + '/' + key; }
    R.draw();
  }

  function rowHtml(r, open) {
    return '<a class="qrow' + (open ? ' on' : '') + '" href="' + R.link('history', r.tracker, r.key) + '"><span class="qbody"><b>' + esc(r.title) + '</b>' +
      '<span class="meta">' + esc(r.shortKey) + (r.project ? ' · ' + esc(r.project) : '') + ' · ' + esc(r.when) + '</span></span>' +
      '<span class="tone ' + r.tone + '">' + esc(r.outcome) + '</span></a>';
  }

  function eventsHtml(t) {
    const shown = t.events.filter((e) => (technical || !e.technical) && (pill === 'all' || e.group === pill));
    if (!shown.length) return '<p class="muted">Nothing of this kind' + (technical ? '' : ' (try Show technical detail)') + '.</p>';
    let h = '';
    let day = '';
    shown.forEach((e) => {
      if (e.day !== day) { day = e.day; h += '<li class="day">' + esc(day) + '</li>'; }
      h += '<li class="ev ' + esc(e.status) + (e.technical ? ' tech' : '') + '"><span class="t">' + esc(e.at) + '</span><span>' + esc(e.text) +
        (e.link ? ' <button class="link small" data-url="' + esc(e.link) + '">open</button>' : '') +
        (e.detail ? '<span class="detail">' + esc(e.detail) + '</span>' : '') +
        (technical ? '<span class="detail">' + esc(e.run) + '</span>' : '') + '</span></li>';
    });
    return '<ul class="evs timeline">' + h + '</ul>';
  }

  function auditHtml() {
    if (!audit) return '';
    if (audit.sample) return '<span class="tone info">Sample: no audit log</span>';
    return audit.ok
      ? '<span class="tone good" title="Ronin recomputed every entry’s fingerprint from the first one">Audit log checked: ' + esc(audit.entries) + ' entries, none changed</span>'
      : '<span class="tone bad">Audit log check failed: ' + esc(audit.error) + '</span>';
  }

  function timelineHtml(t) {
    const agent = t.agent || 'the coding agent';
    const pills = [['all', 'Everything'], ['changes', 'Changes'], ['checks', 'Checks'], ['people', 'People'], ['agent', 'What ' + agent + ' did']];
    let h = '<div class="chips">' + (t.project ? '<span class="chip proj">' + esc(t.project) + '</span>' : '') + '<span class="meta">' + esc(t.shortKey) + ' · ' +
      R.plural(t.runs.length, 'run', 'runs') + ' · ' + t.minutes + ' min of work</span><span class="tone ' + t.tone + '">' + esc(t.outcome) + '</span></div>';
    h += '<h2 class="title">' + esc(t.title) + '</h2>';
    h += '<div class="row"><div class="pills" role="group" aria-label="Show">' + pills.map(([k, label]) =>
      '<button class="fpill' + (pill === k ? ' on' : '') + '" data-act="pill" data-pill="' + k + '" aria-pressed="' + (pill === k) + '">' + esc(label) + '</button>').join('') + '</div>' +
      '<div class="actions"><label class="small"><input type="checkbox" id="tech" data-act="tech"' + (technical ? ' checked' : '') + '> Show technical detail</label>' +
      '<button class="ghost" data-act="copy">Copy as text</button>' + (t.url ? '<button class="ghost" data-url="' + esc(t.url) + '">Open the task</button>' : '') + '</div></div>';
    if (pill === 'agent') {
      h += '<p class="note small">What ' + esc(agent) + ' did, as Ronin recorded it: each time it worked and anything it was refused. Ronin’s checks of its work are under Checks. Its full conversation isn’t saved yet.</p>';
    }
    h += eventsHtml(t);
    if (t.runs.length) {
      h += '<h3>Runs</h3><ul class="plainlist">' + t.runs.map((r) => '<li><b>' + esc(r.label) + '</b> · ' + esc(r.state) + ' · ' + esc(r.when) +
        (r.minutes ? ' · ' + r.minutes + ' min' : '') + (r.told ? '<br><span class="muted small">Told: ' + esc(r.told) + '</span>' : '') + '</li>').join('') + '</ul>';
    }
    return h;
  }

  function render(params) {
    const [tracker, key] = params;
    let h = '<header class="top"><div><p class="date">History</p><h1>What Ronin did</h1></div><div class="actions">' + auditHtml() + '</div></header>';
    h += '<div class="row filters"><input id="h-search" type="search" placeholder="Search by task, title or project" value="' + esc(q) + '" aria-label="Search">' +
      '<select id="h-outcome" aria-label="Outcome">' + outcomes.map(([v, l]) => '<option value="' + v + '"' + (v === outcome ? ' selected' : '') + '>' + esc(l) + '</option>').join('') + '</select></div>';
    if (!rows) return h + '<div class="skeleton"></div>';
    if (!rows.length) return h + '<div class="empty"><strong>Nothing yet.</strong><span class="muted">Every task Ronin works on shows up here, with each step it took.</span></div>';
    const want = (tracker || '') + '/' + (key || '');
    h += '<div class="split history"><nav class="queue" aria-label="Tasks">' + rows.map((r) => rowHtml(r, key && r.key === key && r.tracker === tracker)).join('') + '</nav><section class="panel">';
    if (!key) h += '<p class="muted">Pick a task to see each step Ronin took.</p>';
    else if (!timeline || loadedFor !== want) h += '<div class="skeleton"></div>';
    else h += timelineHtml(timeline);
    return h + '</section></div>';
  }

  async function copy(text) {
    try { await navigator.clipboard.writeText(text); R.toast('Copied. Paste it into a ticket or an email.'); return; } catch (e) { /* fall back */ }
    const area = document.createElement('textarea');
    area.value = text; document.body.appendChild(area); area.select();
    const ok = document.execCommand('copy'); area.remove();
    R.toast(ok ? 'Copied. Paste it into a ticket or an email.' : 'Couldn’t copy here.');
  }

  document.addEventListener('input', (e) => {
    if (e.target.id !== 'h-search') return;
    q = e.target.value;
    clearTimeout(searchTimer);
    searchTimer = setTimeout(loadRows, 300);
  });
  document.addEventListener('change', (e) => {
    if (e.target.id === 'h-outcome') { outcome = e.target.value; loadRows(); }
    if (e.target.id === 'tech') { technical = e.target.checked; R.draw(); }
  });

  R.screen('history', {
    async enter(params) {
      loadRows();
      loadTimeline(params[0], params[1]);
      if (!audit) audit = await R.call('verify_audit', {}, true) || null;
      R.draw();
    },
    render,
    act(act, b) {
      if (act === 'pill') { pill = b.dataset.pill; R.draw(); }
      else if (act === 'copy' && timeline) copy(timeline.text);
    },
  });
}
