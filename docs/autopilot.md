# Autopilot and Sleep

**Autopilot** works through the tasks assigned to you while you are away and leaves draft pull requests. **Sleep** stops all activity until Ronin wakes. Sleep always wins: Autopilot waits while Ronin sleeps.

## Autopilot: work through your tasks while you're away

Going away for a day or a week? Turn on Autopilot and Ronin works through the tasks assigned to
you, one after another, leaving each as a **draft PR** (or a draft answer) for you to review when
you're back. Nothing is merged or sent without a person, exactly as with tasks you start yourself.

```sh
ronin autopilot on --every 30m                # until you turn it off
ronin autopilot on --every 2h --until "2026-12-14 18:00" --only-label overnight
ronin autopilot on --hours 08:00-20:00 --weekdays   # start tasks only in working hours
ronin autopilot status                        # what it is doing, and what it did so far
ronin autopilot off [--stop-current]          # the task it is on finishes, unless --stop-current
```

* **Which tasks.** Open tasks assigned to you (`--assignee`, default your `[ronin] actor`) in the
  default tracker, highest priority and oldest first, except those labelled `ronin-skip` (and,
  with `--only-label`, those without that label). A task Ronin already finished, a person stopped,
  that has no known project, or that failed `--max-tries` times (2) is left alone, and the report
  says why.
* **When.** It checks every `--every` (15 minutes to 12 hours; 30 minutes by default) and right
  after each task finishes. One task at a time.
* **Limits.** `--max-tasks` a day (8) and `--max-cost` a day ($20), by your local day; after
  3 failures in a row it pauses until turned on again. `--until` turns it off at a time.
* **Working hours.** Around the clock by default; `--hours 08:00-20:00` (also past midnight,
  `22:00-06:00`) and `--weekdays` keep new tasks to those hours (a task already started
  finishes). `--hours any` and `--every-day` undo them.
* **Sleep wins.** While Ronin is asleep (below) Autopilot stays on but waits, and carries on
  when Ronin wakes.
* **Where.** Autopilot works inside `ronin serve` (or Ronin Desktop, which also keeps the computer
  awake while it is on). Its state is kept in `autopilot.json` in Ronin's data folder, so it
  carries on after a restart; every on, off, pick and skip is in the audit log.
* **API.** `GET /api/autopilot` (status and report) and `POST /api/autopilot` `{"on": true|false,
  "by": …, "every_mins", "until", "max_tasks_per_day", "max_cost_per_day_usd", "max_tries",
  "only_label", "assignee", "tracker", "hours", "weekdays_only", "stop_current"}`.

## Sleep: nothing happens until Ronin wakes

Done for the day? Put Ronin to sleep and it does nothing until it wakes: no queued or planned
task starts, Autopilot waits, GitHub triggers aren't polled and Ronin's PRs aren't checked.

```sh
ronin sleep --until 09:00          # the next 09:00; or "2026-12-08 09:00"; no --until: until woken
ronin sleep --stop-current         # the task it is on goes back to the queue instead of finishing
ronin wake
```

* The task Ronin is working on finishes first, unless `--stop-current`: then it goes back to the
  queue with its finished steps kept and carries on after waking.
* Tasks queued while asleep (`ronin run`, Start in Ronin Desktop) wait and start when it wakes;
  `ronin run --wait` says Ronin is asleep. Daily start times in Ronin Desktop pass without a start.
* Sleep is kept in `sleep.json` in Ronin's data folder, so it holds across restarts, and a wake
  time that passed while the computer was off wakes Ronin as soon as it is back. Every sleep and
  wake is in the audit log.
* **API.** `GET /api/sleep` and `POST /api/sleep` `{"asleep": true|false, "by": …, "until":
  RFC 3339 or absent, "stop_current": false}`.

---

[Back to the README](../README.md)
