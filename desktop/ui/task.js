// Task: one task, live. The six steps with what Ronin did in each, what it understood the task
// to mean, and the operator's two levers: Stop, and "That's not what the task means".
{
  const { esc } = R;
  let view = null;
  let loadedFor = '';
  let fixing = false;   // the "what it means" box is open
  let timing = false;   // the "Start later" row is open

  async function load(params, quiet) {
    const [tracker, key] = params;
    if (!key) return;
    const next = quiet ? await R.invoke('get_task', { key, tracker }).catch(() => null) : await R.call('get_task', { key, tracker }, true);
    if (next) { view = next; loadedFor = tracker + '/' + key; }
    R.draw();
  }

  const item = () => ({ key: view.key, tracker: view.tracker, mode: view.mode, title: view.title });

  function stepHtml(s, i) {
    const mark = s.status === 'done' ? '✓' : s.status === 'stopped' ? '!' : String(i + 1);
    const lines = s.lines.map((l) =>
      '<li class="ev ' + esc(l.status) + '"><span class="t">' + esc(l.at) + '</span><span>' + esc(l.text) +
      (l.detail ? '<span class="detail">' + esc(l.detail) + '</span>' : '') + '</span></li>').join('');
    const now = s.status === 'now' ? ' <span class="pill next">now</span>' : '';
    return '<li class="step ' + s.status + '"><span class="mark" aria-hidden="true">' + mark + '</span><div><b>' + esc(s.label) + '</b>' + now +
      (lines ? '<ul class="evs">' + lines + '</ul>' : '') + '</div></li>';
  }

  function render(params) {
    const want = (params[0] || '') + '/' + (params[1] || '');
    if (!view || loadedFor !== want) return '<a class="back" href="#today">← Today</a><h1>Loading the task…</h1><div class="skeleton"></div>';
    const v = view;
    const busy = R.busy ? ' disabled' : '';
    const tone = v.state === 'stuck' ? ' warn' : v.state === 'working' || v.state === 'queued' || v.state === 'planned' ? ' live' : '';
    let h = '<a class="back" href="#today">← Today</a>';
    h += '<header class="top"><div><div class="chips"><span class="chip">' + esc(v.job) + '</span>' +
      (v.project ? '<span class="chip proj">' + esc(v.project) + '</span>' : '') +
      '<span class="meta">' + esc(v.shortKey) + (v.minutes ? ' · ' + v.minutes + ' min' : '') + '</span></div>' +
      '<h1>' + esc(v.title) + '</h1></div></header>';
    h += '<p class="headline' + tone + '" role="status">' + esc(v.headline) + '</p>';
    if (v.why) h += '<p class="note warn">' + esc(v.why) + '</p>';
    h += '<div class="split"><section class="panel" aria-label="Steps"><h2>WHAT RONIN IS DOING</h2><ol class="stepper">' + v.steps.map(stepHtml).join('') + '</ol></section>';
    h += '<aside class="panel side-panel" aria-label="What Ronin understood"><h2>WHAT RONIN UNDERSTOOD</h2><p class="understood">' + esc(v.understood) + '</p>' +
      '<p class="muted small">' + esc(v.approach) + '</p>';
    if (v.told) h += '<p class="told"><b>You told Ronin:</b> ' + esc(v.told) + '</p>';
    if (fixing) {
      h += '<label class="field"><span>What does the task mean?</span><textarea id="fix-note" rows="4" placeholder="For example: only the supplier name should change, not the address."></textarea></label>' +
        '<div class="actions"><button class="primary small-btn" data-act="redirect"' + busy + '>' + (v.state === 'working' || v.state === 'queued' ? 'Stop and start again with this' : 'Start again with this') + '</button>' +
        '<button class="ghost" data-act="fix-close">Cancel</button></div>';
    } else {
      h += '<button class="outline" data-act="fix-open">That’s not what the task means</button>';
    }
    h += '<hr><div class="stack">';
    if (v.state === 'working' || v.state === 'queued') h += '<button class="ghost danger" data-act="stop"' + busy + '>Stop this task</button><span class="small muted">Nothing reaches the project; the work so far stays on Ronin’s branch.</span>';
    if (v.state === 'not_started') {
      h += '<button class="primary" data-act="start"' + busy + '>Start</button>';
      if (!timing && v.project) h += '<button class="ghost" data-act="times">Start later</button>';
    }
    if (v.state === 'planned' && !timing) {
      h += '<button class="primary" data-act="start-now"' + busy + '>Start now instead</button><button class="ghost" data-act="times">Change the time</button>';
    }
    if (v.state === 'stuck') {
      h += '<button class="amber" data-act="retry"' + busy + '>Try again</button>';
      if (!timing) h += '<button class="ghost" data-act="times">Try again later</button>';
    }
    if (timing) h += R.laterHtml({ key: v.key, scheduled: v.state === 'planned', what: v.state === 'stuck' ? 'Try again' : 'Start' });
    if (v.prUrl) h += '<button class="link" data-url="' + esc(v.prUrl) + '">See the draft for the reviewer</button>';
    if (v.url) h += '<button class="link" data-url="' + esc(v.url) + '">Open the task where it came from</button>';
    h += '<a class="link" href="' + R.link('history', v.tracker, v.key) + '">Every step, with times (History)</a></div></aside></div>';
    return h;
  }

  R.screen('task', {
    nav: 'today',
    enter(params) { fixing = false; timing = false; load(params); },
    render,
    async act(act, b) {
      if (!view) return;
      if (R.laterAct(act, b)) return;
      if (act === 'times') { timing = true; R.laterOpen(); R.draw(); }
      else if (act === 'close-times') { timing = false; R.draw(); }
      else if (act === 'plan' || act === 'plan-other') {
        const at = act === 'plan' ? b.dataset.at : document.getElementById('t-other').value;
        const day = R.laterDay();
        if (!day) { R.toast('Pick a day first.'); return; }
        const runId = view.state === 'planned' ? view.runId : null;
        if (await R.call('plan', { item: item(), at, day, runId }) !== undefined) { timing = false; load([view.tracker, view.key], true); }
      } else if (act === 'start-now') {
        if (await R.call('start_now', { item: item(), runId: view.state === 'planned' ? view.runId : null }) !== undefined) { timing = false; load([view.tracker, view.key], true); }
      } else if (act === 'unplan') {
        if (await R.call('unplan', { key: view.key, tracker: view.tracker, runId: view.runId }) !== undefined) { timing = false; load([view.tracker, view.key], true); }
      } else if (act === 'fix-open') { fixing = true; R.draw(); const t = document.getElementById('fix-note'); if (t) t.focus(); }
      else if (act === 'fix-close') { fixing = false; R.draw(); }
      else if (act === 'redirect') {
        const note = (document.getElementById('fix-note') || {}).value || '';
        const next = await R.call('redirect', { item: item(), runId: view.runId, note });
        if (next) { view = next; fixing = false; R.toast('Ronin is starting again with what you said.'); }
        R.draw();
      } else if (act === 'stop') {
        const next = await R.call('stop_task', { key: view.key, tracker: view.tracker, runId: view.runId });
        if (next) { view = next; R.toast('Stopped.'); }
        R.draw();
      } else if (act === 'start') {
        if (await R.call('start', { item: item() }) !== undefined) load([view.tracker, view.key], true);
      } else if (act === 'retry') {
        if (await R.call('try_again', { runId: view.runId, retry: view.retry, item: item() }) !== undefined) load([view.tracker, view.key], true);
      }
    },
    tick(params) { if (!fixing && !timing) load(params, true); },
  });
}
