// Ronin dashboard. Every value from the API is rendered with textContent, never as HTML.
"use strict";

const $ = (id) => document.getElementById(id);
const el = (tag, props = {}, ...children) => {
  const node = document.createElement(tag);
  for (const [k, v] of Object.entries(props)) {
    if (k === "class") node.className = v;
    else if (k.startsWith("on")) node.addEventListener(k.slice(2), v);
    else node.setAttribute(k, v);
  }
  for (const c of children) node.append(c instanceof Node ? c : document.createTextNode(String(c ?? "")));
  return node;
};

for (const key of ["token", "actor"]) {
  const input = $(key);
  input.value = sessionStorage.getItem("ronin." + key) || "";
  input.addEventListener("change", () => sessionStorage.setItem("ronin." + key, input.value.trim()));
}

let selectedRun = null;

async function api(path, options = {}) {
  const headers = { "content-type": "application/json" };
  const token = $("token").value.trim();
  if (token) headers.authorization = "Bearer " + token;
  const response = await fetch(path, { ...options, headers });
  const text = await response.text();
  const body = text ? JSON.parse(text) : null;
  if (!response.ok) throw new Error((body && body.error) || response.statusText);
  return body;
}

function flash(message, isError = false) {
  const node = $("flash");
  node.textContent = message;
  node.className = isError ? "error" : "";
  node.hidden = false;
  clearTimeout(flash.timer);
  flash.timer = setTimeout(() => (node.hidden = true), 6000);
}

const when = (iso) => (iso ? new Date(iso).toLocaleString() : "");
const dollars = (usd) => (usd == null ? "" : "$" + Number(usd).toFixed(4));
const short = (id) => String(id).slice(-8);

function actor() {
  const who = $("actor").value.trim();
  if (!who) throw new Error("Enter your name first: approvals are recorded under it.");
  return who;
}

async function decide(id, action, extra = {}) {
  try {
    const body = { by: actor(), ...extra };
    if (action === "reject") body.note = prompt("Why reject? (optional)") || null;
    const draft = await api(`/api/drafts/${id}/${action}`, { method: "POST", body: JSON.stringify(body) });
    flash(`Draft ${short(id)}: ${draft.status}`);
  } catch (e) {
    flash(e.message, true);
  }
  refresh();
}

function renderDrafts(drafts) {
  const box = $("drafts");
  box.replaceChildren();
  $("draft-count").textContent = drafts.length ? `(${drafts.length})` : "";
  if (!drafts.length) box.append(el("p", { class: "empty" }, "No drafts waiting."));
  for (const d of drafts) {
    const approved = d.status === "approved";
    box.append(
      el("div", { class: "draft" },
        el("div", { class: "meta" }, `${d.target.channel}:${d.target.address} · ${d.status} · ${when(d.created_at)} · ${d.id}`),
        d.subject ? el("strong", {}, d.subject) : "",
        el("pre", {}, d.body),
        el("div", { class: "actions" },
          approved
            ? el("button", { class: "primary", onclick: () => decide(d.id, "send") }, "Send")
            : el("button", { class: "primary", onclick: () => confirm("Approve and send this draft now?") && decide(d.id, "approve", { send: true }) }, "Approve & send"),
          approved ? "" : el("button", { onclick: () => decide(d.id, "approve") }, "Approve only"),
          el("button", { class: "danger", onclick: () => decide(d.id, "reject") }, "Reject"),
        ),
      ),
    );
  }
}

function renderRuns(runs) {
  const body = $("runs");
  body.replaceChildren();
  if (!runs.length) body.append(el("tr", {}, el("td", { colspan: "6", class: "empty" }, "No runs yet.")));
  for (const r of runs) {
    const active = !["completed", "failed", "cancelled"].includes(r.state);
    const row = el("tr", { class: "clickable", onclick: () => showRun(r.id) },
      el("td", {}, el("button", { class: "small link", title: "Open this task's timeline", onclick: (e) => { e.stopPropagation(); openTask(r.task_key); } }, r.task_key)),
      el("td", {}, r.mode + (r.dry_run ? " (dry)" : "")),
      el("td", { class: "state-" + r.state }, r.state),
      el("td", {}, dollars(r.usage && r.usage.cost)),
      el("td", {}, when(r.updated_at)),
      el("td", {},
        active ? el("button", { class: "small danger", onclick: (e) => { e.stopPropagation(); runAction(r.id, "cancel"); } }, "Cancel") : "",
        ["blocked", "paused"].includes(r.state) ? el("button", { class: "small", onclick: (e) => { e.stopPropagation(); runAction(r.id, "requeue"); } }, "Requeue") : "",
      ),
    );
    body.append(row);
  }
}

async function runAction(id, action) {
  try {
    await api(`/api/runs/${id}/${action}`, { method: "POST", body: "{}" });
    flash(`Run ${short(id)}: ${action} ok`);
  } catch (e) {
    flash(e.message, true);
  }
  refresh();
}

async function showRun(id) {
  selectedRun = id;
  try {
    const { run, steps, artifacts } = await api(`/api/runs/${id}`);
    $("detail").hidden = false;
    $("detail-title").textContent = `${run.task_key} · ${run.mode} · ${run.state} · ${run.id}`;
    $("detail-summary").textContent = run.summary || run.error || "(no summary yet)";
    $("detail-steps").replaceChildren(...steps.map((s) => el("li", {}, `${s.name}: ${s.status}${s.error ? " — " + s.error : ""}`)));
    $("detail-artifacts").replaceChildren(...artifacts.map((a) => {
      const c = a.content || {};
      return el("li", {}, `${a.kind}: ${a.name}`, c.url ? el("span", {}, " — " + c.url) : "");
    }));
  } catch (e) {
    flash(e.message, true);
  }
}

function renderAudit(entries) {
  const body = $("audit");
  body.replaceChildren();
  for (const e of entries.slice(-50).reverse()) {
    const a = e.entry;
    const who = a.actor.type === "human" ? "human:" + a.actor.id : a.actor.type;
    body.append(el("tr", {}, el("td", {}, e.seq), el("td", {}, when(a.at)), el("td", {}, who), el("td", {}, a.action), el("td", {}, a.subject)));
  }
}

// ---- tasks: history and timeline ------------------------------------------------------------

let selectedTask = null;

const OUTCOME_LABEL = {
  not_started: "not started", queued: "queued", running: "running", blocked: "blocked",
  failed: "failed", cancelled: "cancelled", reported: "reported", delivered: "delivered",
  pr_open: "PR open", merged: "merged", pr_closed: "PR closed",
};

function duration(ms) {
  if (ms == null) return "";
  const s = Math.floor(ms / 1000);
  if (s < 60) return (ms / 1000).toFixed(1) + "s";
  if (s < 3600) return `${Math.floor(s / 60)}m ${String(s % 60).padStart(2, "0")}s`;
  return `${Math.floor(s / 3600)}h ${String(Math.floor((s % 3600) / 60)).padStart(2, "0")}m`;
}

const time = (iso) => (iso ? new Date(iso).toLocaleTimeString() : "");

/// Only http(s) links become anchors; anything else stays text.
function link(url, text) {
  if (!/^https?:\/\//i.test(url || "")) return el("span", {}, text || url || "");
  return el("a", { href: url, target: "_blank", rel: "noopener noreferrer" }, text || url);
}

function historyQuery() {
  const form = new FormData($("history-filter"));
  const params = new URLSearchParams();
  for (const key of ["q", "outcome", "mode"]) {
    const value = String(form.get(key) || "").trim();
    if (value) params.set(key, value);
  }
  const days = Number(form.get("since") || 0);
  if (days) params.set("since", new Date(Date.now() - days * 86400000).toISOString());
  if (form.get("include_idle") === "on") params.set("include_idle", "true");
  params.set("limit", "200");
  return "/api/history?" + params.toString();
}

function renderHistory(rows) {
  const body = $("history");
  body.replaceChildren();
  $("history-count").textContent = rows.length ? `(${rows.length})` : "";
  if (!rows.length) body.append(el("tr", {}, el("td", { colspan: "9", class: "empty" }, "No tasks match.")));
  for (const r of rows) {
    const pr = r.pr ? `#${r.pr.number} ${r.pr.state}${r.pr.checks ? ", checks " + r.pr.checks : ""}` : "";
    body.append(
      el("tr", { class: "clickable" + (selectedTask === r.task.key ? " selected" : ""), onclick: () => openTask(r.task.key) },
        el("td", {}, r.task.key),
        el("td", {}, r.task.title),
        el("td", {}, el("span", { class: "outcome outcome-" + r.outcome }, OUTCOME_LABEL[r.outcome] || r.outcome)),
        el("td", {}, r.runs),
        el("td", {}, r.latest_mode || ""),
        el("td", {}, duration(r.working_ms)),
        el("td", {}, dollars(r.cost)),
        el("td", {}, pr),
        el("td", {}, when(r.last_activity)),
      ),
    );
  }
}

async function loadHistory() {
  try {
    renderHistory(await api(historyQuery()));
  } catch (e) {
    flash(e.message, true);
  }
}

function openTask(key) {
  selectedTask = key;
  history.replaceState(null, "", "#task=" + encodeURIComponent(key));
  $("artifact").hidden = true;
  showTask(true);
}

function phaseBar(phases) {
  const total = phases.reduce((sum, p) => sum + Math.max(p.duration_ms, 1), 0);
  return el("div", { class: "phases", title: "Time per phase" },
    ...phases.map((p) => {
      const part = el("span", { class: "phase phase-" + p.phase, title: `${p.phase}: ${duration(p.duration_ms)} (${p.events} events)` },
        `${p.phase} ${duration(p.duration_ms)}`);
      part.style.flexGrow = String(Math.max(p.duration_ms, 1) / total);
      return part;
    }),
  );
}

function eventRow(e) {
  let more = "";
  if (e.link && e.link.startsWith("art_")) {
    more = el("button", { class: "small", onclick: () => showArtifact(e.link, e.detail || e.title) }, "View");
  } else if (e.link) {
    more = link(e.link, "open");
  }
  return el("li", { class: "event status-" + e.status },
    el("span", { class: "at", title: when(e.at) }, time(e.at)),
    el("span", { class: "mark" }, { ok: "✓", failed: "✗", blocked: "■", running: "…", info: "·" }[e.status] || "·"),
    el("span", { class: "phase-tag phase-" + e.phase }, e.phase),
    el("span", { class: "what" },
      el("span", { class: "title" }, e.title),
      e.duration_ms != null ? el("span", { class: "took" }, " " + duration(e.duration_ms)) : "",
      e.detail ? el("span", { class: "detail" }, e.detail) : "",
      e.actor && e.actor !== "ronin" && e.actor !== "system" ? el("span", { class: "detail" }, "by " + e.actor) : "",
    ),
    el("span", { class: "more" }, more),
  );
}

function runCard(run, events) {
  const facts = [
    run.state + (run.dry_run ? " (dry run)" : ""),
    run.duration_ms != null ? "took " + duration(run.duration_ms) : "",
    run.started_at ? "started " + when(run.started_at) : "queued " + when(run.created_at),
    run.finished_at ? "finished " + when(run.finished_at) : "",
    dollars(run.cost),
    `${run.llm_calls} model call(s)`,
    run.attempt > 1 ? `attempt ${run.attempt}` : "",
  ].filter(Boolean).join(" · ");
  return el("div", { class: "run" },
    el("div", { class: "run-head" },
      el("strong", {}, run.mode),
      el("span", { class: "state-" + run.state }, " " + facts),
      el("span", { class: "muted" }, " " + run.id),
    ),
    run.ask ? el("div", { class: "io" }, el("span", { class: "label" }, "Input "), run.ask) : "",
    run.phases.length ? phaseBar(run.phases) : "",
    run.pr ? el("div", { class: "io" }, el("span", { class: "label" }, "Pull request "),
      link(run.pr.url, `#${run.pr.number}`),
      ` ${run.pr.state}${run.pr.checks ? " · checks " + run.pr.checks : ""}${run.pr.review ? " · review " + run.pr.review : ""}`,
      run.pr.merged_at ? ` · merged ${when(run.pr.merged_at)}` : "") : "",
    el("ol", { class: "events" }, ...events.map(eventRow)),
    run.summary ? el("div", { class: "io" }, el("span", { class: "label" }, "Output "), run.summary) : "",
    run.error ? el("div", { class: "io error" }, el("span", { class: "label" }, "Error "), run.error) : "",
  );
}

async function showTask(scroll = false) {
  if (!selectedTask) return;
  try {
    const t = await api(`/api/tasks/${encodeURIComponent(selectedTask)}/timeline`);
    $("task").hidden = false;
    $("task-title").replaceChildren(
      el("span", {}, `${t.task.key} — ${t.task.title} `),
      el("span", { class: "outcome outcome-" + t.outcome }, OUTCOME_LABEL[t.outcome] || t.outcome),
    );
    $("task-facts").replaceChildren(
      [
        t.started_at ? "started " + when(t.started_at) : "",
        t.finished_at ? "finished " + when(t.finished_at) : "",
        t.elapsed_ms != null ? "elapsed " + duration(t.elapsed_ms) : "",
        "working " + duration(t.working_ms),
        "cost " + dollars(t.cost),
        t.task.repo || "",
        t.task.assignee ? "assignee " + t.task.assignee : "",
      ].filter(Boolean).join(" · ") + " ",
      t.task.url ? link(t.task.url, "ticket") : "",
    );
    const runs = t.runs.slice().reverse();
    $("task-runs").replaceChildren(
      ...(runs.length
        ? runs.map((r) => runCard(r, t.events.filter((e) => e.run_id === r.id)))
        : [el("p", { class: "empty" }, "Ronin has not run on this task yet.")]),
    );
    if (scroll) $("task").scrollIntoView({ behavior: "smooth", block: "start" });
  } catch (e) {
    flash(e.message, true);
  }
}

async function showArtifact(id, title) {
  try {
    const a = await api(`/api/tasks/${encodeURIComponent(selectedTask)}/artifacts/${encodeURIComponent(id)}`);
    const c = a.content || {};
    const body = c.type === "text" ? c.body : c.type === "link" ? c.url : JSON.stringify(c.value, null, 2);
    $("artifact-title").textContent = `${title} · ${a.kind} · ${when(a.created_at)}`;
    $("artifact-body").textContent = body;
    $("artifact").hidden = false;
    $("artifact").scrollIntoView({ behavior: "smooth", block: "nearest" });
  } catch (e) {
    flash(e.message, true);
  }
}

$("task-close").addEventListener("click", () => {
  selectedTask = null;
  $("task").hidden = true;
  history.replaceState(null, "", location.pathname);
  loadHistory();
});
$("artifact-close").addEventListener("click", () => ($("artifact").hidden = true));
$("history-filter").addEventListener("change", loadHistory);
$("history-filter").addEventListener("submit", (e) => { e.preventDefault(); loadHistory(); });
$("history-filter").elements.q.addEventListener("input", () => {
  clearTimeout(loadHistory.timer);
  loadHistory.timer = setTimeout(loadHistory, 300);
});
{
  const m = location.hash.match(/^#task=(.+)$/);
  if (m) openTask(decodeURIComponent(m[1]));
}

async function refresh() {
  try {
    const [status, drafts, runs, audit] = await Promise.all([
      api("/api/status"),
      api("/api/drafts?status=pending,approved"),
      api("/api/runs?limit=50"),
      api("/api/audit?limit=2000"),
    ]);
    $("policy").textContent = "send: " + status.send_policy;
    $("policy").className = "pill " + status.send_policy;
    $("mode").textContent = status.read_only ? "read-only API" : "changes allowed with token";
    renderDrafts(drafts);
    renderRuns(runs);
    renderAudit(audit);
    if (selectedRun) showRun(selectedRun);
    loadHistory();
    if (selectedTask) showTask();
  } catch (e) {
    flash(e.message, true);
  }
}

$("enqueue").addEventListener("submit", async (event) => {
  event.preventDefault();
  const form = new FormData(event.target);
  const body = {
    task: form.get("task").trim(),
    mode: form.get("mode"),
    ask: form.get("ask").trim() || null,
    reply_to: form.get("reply_to").trim() || null,
    dry_run: form.get("dry_run") === "on",
  };
  try {
    const run = await api("/api/runs", { method: "POST", body: JSON.stringify(body) });
    flash(`Queued ${run.task_key} (${run.mode}) as ${run.id}`);
    event.target.reset();
  } catch (e) {
    flash(e.message, true);
  }
  refresh();
});

$("verify").addEventListener("click", async () => {
  try {
    const result = await api("/api/audit/verify");
    $("verify-result").textContent = result.ok ? `intact (${result.entries} entries)` : "BROKEN: " + result.error;
  } catch (e) {
    flash(e.message, true);
  }
});

refresh();
setInterval(refresh, 4000);
