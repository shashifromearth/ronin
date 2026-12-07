# Task history, timelines and planned runs

Every task Ronin works on can be traced from start to finish, with nothing extra to configure.

* **History.** The dashboard's *Tasks* table (and `ronin tasks history`) lists every task Ronin
  ran, latest activity first, with its outcome (`merged`, `pr_open`, `blocked`, `failed`…), runs,
  time worked and cost. Filter by text, outcome, mode or time window.
* **Timeline.** Click a task (or `ronin tasks timeline PROJ-42`) to see each run: when it was
  queued, started and finished, the input it was given, time per phase (prepare, plan,
  reproduce, implement, test, deliver), and every step in order — model calls, each coding agent
  attempt, every command with its exit code and duration, files written, commit, push, the draft
  PR, approvals and escalations. Test reports, plans and agent reports open in place.
* **Test stages.** Verification is reported per stage — `check`, `unit`, `integration`, `smoke`,
  `lint` — with test counts read from cargo, pytest, Jest/Vitest, Mocha, Go, Maven and
  `dotnet test`. Configure `integration` and `smoke` in `[modes.development.commands]`.
* **After the draft.** `ronin serve` checks the PRs Ronin opened every `pr_sync_secs` (5 minutes
  by default; `ronin pr sync` does it once) and records when one is marked ready, its checks and
  review change, or it is merged or closed. It only reads from the code host.

Timelines are built from what runs already record (state changes, steps, artifacts and the
hash-chained audit log), so they cover runs from before this feature too. The API serves them at
`GET /api/history` and `GET /api/tasks/{key}/timeline`; the dashboard links a task as
`/#task=PROJ-42`.

* **Planned runs.** A run can wait in the queue for a start time: `ronin run KEY --at 15:00`
  (or `2026-12-24 09:30`), `start_at` on `POST /api/runs`, and `POST /api/runs/{id}/plan`
  `{"start_at": …|null, "by": …}` to move it or start it now (recorded in the audit log). The
  time is kept with the run, so a plan survives restarts; a time that passed while Ronin was off
  starts as soon as it is back.
* **Live changes.** `GET /api/events` is a Server-Sent Events stream: one `change` event per
  write to the store (run states, drafts, tasks, audit entries), so a screen redraws when
  something happens instead of polling.

---

[Back to the README](../README.md)
