// Reviewer view: Ronin's finished work, one package at a time. Risk first, the file to look at
// first, the checks, then Approve (marks the draft PR ready for review) or Send back (Ronin
// works on it again with the note). Keys: J/K next and previous, A approve, R send back, O open.
{
  const { esc } = R;
  let view = null;
  let selected = '';     // pr url
  let sending = false;   // the send-back box is open
  let loadedAt = 0;

  async function load(quiet) {
    const next = quiet ? await R.invoke('get_review').catch(() => null) : await R.call('get_review', {}, true);
    if (next) {
      view = next;
      loadedAt = Date.now();
      if (!view.waiting.concat(view.approved).some((p) => p.prUrl === selected)) selected = view.waiting.length ? view.waiting[0].prUrl : '';
      R.badge('nav-review', view.waiting.length);
    }
    R.draw();
  }

  const all = () => (view ? view.waiting.concat(view.approved) : []);
  const current = () => all().find((p) => p.prUrl === selected);
  const item = (p) => ({ key: p.key, tracker: p.tracker, mode: p.mode, title: p.title });
  const riskWord = { low: 'Low risk', medium: 'Medium risk', high: 'High risk' };

  function move(by) {
    const list = view ? view.waiting : [];
    if (!list.length) return;
    let i = list.findIndex((p) => p.prUrl === selected);
    i = i < 0 ? 0 : Math.min(list.length - 1, Math.max(0, i + by));
    selected = list[i].prUrl;
    sending = false;
    R.draw();
  }

  function rowHtml(p) {
    return '<button class="qrow' + (p.prUrl === selected ? ' on' : '') + '" data-act="pick" data-pr="' + esc(p.prUrl) + '">' +
      '<span class="risk-dot ' + p.risk + '" aria-label="' + riskWord[p.risk] + '"></span><span class="qbody"><b>' + esc(p.title) + '</b>' +
      '<span class="meta">' + esc(p.shortKey) + (p.project ? ' · ' + esc(p.project) : '') + ' · ' + esc(p.opened) + '</span></span></button>';
  }

  function fileHtml(f) {
    return '<tr><td class="path">' + esc(f.path) + (f.sensitive ? ' <span class="chip unknown">' + esc(f.sensitive) + '</span>' : '') + (f.test ? ' <span class="chip">test</span>' : '') + '</td>' +
      '<td class="num plus">+' + f.plus + '</td><td class="num minus">−' + f.minus + '</td><td class="muted small">' + esc(f.change) + '</td></tr>';
  }

  function detailHtml(p) {
    const busy = R.busy ? ' disabled' : '';
    const approved = p.prState === 'open';
    let h = '<div class="chips"><span class="chip">' + esc(p.job) + '</span>' + (p.project ? '<span class="chip proj">' + esc(p.project) + '</span>' : '') +
      '<span class="meta">' + esc(p.shortKey) + ' · PR #' + p.prNumber + ' · ' + p.minutes + ' min of work</span></div>';
    h += '<h2 class="title">' + esc(p.title) + '</h2>';
    h += '<div class="risk ' + p.risk + '"><b>' + riskWord[p.risk] + '</b>' +
      (p.riskWhy.length ? '<ul>' + p.riskWhy.map((r) => '<li>' + esc(r) + '</li>').join('') + '</ul>' : '<span> · small change, checks pass, nothing sensitive.</span>') + '</div>';
    if (p.firstLook) {
      h += '<div class="first"><span class="label">LOOK AT THIS FIRST</span><code>' + esc(p.firstLook.path) + '</code><span class="muted small">' + esc(p.firstLookWhy) + '</span></div>';
    }
    if (p.told) h += '<p class="told"><b>Ronin was told:</b> ' + esc(p.told) + '</p>';
    if (p.what.length) h += '<h3>What Ronin did</h3><ul class="plainlist">' + p.what.map((w) => '<li>' + esc(w) + '</li>').join('') + '</ul>';
    h += '<h3>Checks</h3>';
    if (p.proved) h += '<p class="ok-line">✓ A test failed before the change and passes after it.</p>';
    h += p.checks.length ? '<ul class="checks">' + p.checks.map((c) => '<li class="' + (c.ok ? 'ok' : 'bad') + '"><span>' + (c.ok ? '✓' : '✗') + '</span><code>' + esc(c.command) + '</code><span class="muted small">' +
      (c.when === 'before' ? 'before the change' : 'after the change') + (c.detail ? ', ' + esc(c.detail) : '') + '</span></li>').join('') + '</ul>' : '<p class="muted">No checks ran.</p>';
    if (p.hostChecks) h += '<p class="muted small">On GitHub: checks ' + esc(p.hostChecks) + '.</p>';
    h += '<h3>Files</h3>';
    if (p.files.length) h += '<table class="files"><tbody>' + p.files.map(fileHtml).join('') + '</tbody></table>';
    else h += '<p class="muted">' + esc(p.filesNote || 'The file list is on the PR.') + '</p>';
    if (p.roninRisks.length) h += '<h3>Ronin’s own notes</h3><ul class="plainlist">' + p.roninRisks.map((r) => '<li>' + esc(r) + '</li>').join('') + '</ul>';
    h += '<div class="decide">';
    if (approved) {
      h += '<p class="ok-line">Approved: marked ready for review. Merging stays on GitHub.</p><button class="outline" data-url="' + esc(p.prUrl) + '">Open the PR <kbd>O</kbd></button>';
    } else if (sending) {
      h += '<label class="field"><span>What should Ronin change?</span><textarea id="back-note" rows="3" placeholder="For example: keep the old function name; callers outside this repo use it."></textarea></label>' +
        '<div class="actions"><button class="amber" data-act="send-back"' + busy + '>Send back to Ronin</button><button class="ghost" data-act="back-close">Cancel</button></div>';
    } else {
      h += '<button class="primary" data-act="approve"' + busy + '>Approve <kbd>A</kbd></button>' +
        '<button class="outline" data-act="back-open">Send back <kbd>R</kbd></button>' +
        '<button class="ghost" data-url="' + esc(p.prUrl) + '">Open the PR <kbd>O</kbd></button>';
      h += '<p class="small muted">Approve marks the draft PR ready for review under your name (' + esc(view.me) + '). Ronin never merges.</p>';
    }
    h += '</div><p class="small"><a class="link" href="' + R.link('history', p.tracker, p.key) + '">Every step Ronin took, with times</a></p>';
    return h;
  }

  function render() {
    if (!view) return '<h1>Reviewer view</h1><div class="skeleton"></div>';
    let h = '';
    if (view.status === 'sample') h += '<p class="note">Sample work to review. Nothing here reaches GitHub.</p>';
    const n = view.waiting.length;
    h += '<header class="top"><div><p class="date">Reviewer view</p><h1>' + (n ? R.plural(n, 'package', 'packages') + ' waiting for you' : 'Nothing waiting for you') + '</h1></div>' +
      '<p class="keys small muted"><kbd>J</kbd> <kbd>K</kbd> next, previous · <kbd>A</kbd> approve · <kbd>R</kbd> send back · <kbd>O</kbd> open the PR</p></header>';
    if (!all().length) {
      return h + '<div class="empty"><strong>All reviewed.</strong><span class="muted">When Ronin finishes a change, it shows up here as one package: what changed, the checks, and where to look first.</span></div>';
    }
    const p = current();
    h += '<div class="split review"><nav class="queue" aria-label="Packages">' + view.waiting.map(rowHtml).join('');
    if (view.approved.length) h += '<p class="qhead">APPROVED, WAITING TO MERGE</p>' + view.approved.map(rowHtml).join('');
    h += '</nav><section class="panel">' + (p ? detailHtml(p) : '<p class="muted">Pick a package.</p>') + '</section></div>';
    return h;
  }

  async function decide(cmd, args, said) {
    const before = view.waiting.findIndex((p) => p.prUrl === selected);
    const next = await R.call(cmd, args);
    if (!next) return;
    view = next;
    sending = false;
    R.toast(said);
    // The next package opens by itself.
    const list = view.waiting;
    selected = list.length ? list[Math.min(Math.max(before, 0), list.length - 1)].prUrl : (view.approved[0] || {}).prUrl || '';
    R.badge('nav-review', list.length);
    R.draw();
  }

  R.screen('review', {
    enter() { sending = false; load(false); },
    render,
    act(act, b) {
      const p = current();
      if (act === 'pick') { selected = b.dataset.pr; sending = false; R.draw(); }
      else if (act === 'approve' && p) decide('approve', { prUrl: p.prUrl }, 'Approved: ' + p.shortKey + ' is ready for review.');
      else if (act === 'back-open') { sending = true; R.draw(); const t = document.getElementById('back-note'); if (t) t.focus(); }
      else if (act === 'back-close') { sending = false; R.draw(); }
      else if (act === 'send-back' && p) {
        const note = (document.getElementById('back-note') || {}).value || '';
        decide('send_back', { item: item(p), note }, 'Sent back: Ronin is working on ' + p.shortKey + ' again.');
      }
    },
    key(e) {
      const p = current();
      const k = e.key.toLowerCase();
      if (k === 'j') move(1);
      else if (k === 'k') move(-1);
      else if (k === 'a' && p && p.prState === 'draft' && !R.busy) decide('approve', { prUrl: p.prUrl }, 'Approved: ' + p.shortKey + ' is ready for review.');
      else if (k === 'r' && p && p.prState === 'draft') { e.preventDefault(); sending = true; R.draw(); const t = document.getElementById('back-note'); if (t) t.focus(); }
      else if (k === 'o' && p) R.call('open_url', { url: p.prUrl }, true);
      else return;
      e.preventDefault();
    },
    // Packages change slowly; look again every 15 seconds, not while a note is being written.
    tick() { if (!sending && Date.now() - loadedAt > 15000) load(true); },
  });
}
