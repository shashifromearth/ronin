# Triggers: start Ronin from GitHub

Label an issue `ronin:fix`, or comment `/ronin fix` on it, and Ronin picks it up: it reads the
issue, does the work in its own worktree, runs the project's tests and opens a draft pull request.
It's the same run as typing `ronin run acme/api#17 --mode development` yourself, without having
to be at the terminal.

## Why a developer would want this

* **Hand off from wherever you are.** On your phone, in a code review, or while reading an issue in
  the browser: one comment, and the work is queued on your own machine.
* **Keep your issue tracker as the to-do list.** Put a label on the issues you would hand to Ronin
  while you triage your backlog, and they turn into draft PRs while you work on something else.
* **Ask for a review where the pull request is.** Comment `/ronin review` on a PR and Ronin drafts
  its review comments on it, for you to read and release.
* **No server to expose.** Ronin polls GitHub. It needs no public URL, no webhook secret and no
  open port, so it works from a laptop behind a home router.

## Set it up

Triggers need GitHub Issues as a tracker (Ronin reads the issue a trigger names) and the
`github_token` secret. Then add `[triggers.github]`:

```toml
[trackers.github]
repos = ["you/project"]

[triggers]
# Everything below is optional; these are the defaults.
# poll_secs = 60
# allowed_users = ["me"]       # "me" is whoever owns the github_token
# allow_collaborators = false
# max_runs_per_hour = 4
# max_cost_usd = 2.0           # cap per triggered run, below [budget] max_cost
# command = "/ronin"

[triggers.github]
# repos = ["you/project"]      # default: the repos of [trackers.github]
```

```sh
ronin secrets set github_token   # read access to issues and pull requests of the watched repos
ronin config check               # "triggers github: token of @you; allowed: me"
ronin triggers check             # what would run right now, and why or why not
ronin serve                      # polls every poll_secs and runs what was asked for
```

There's no need to keep `ronin serve` running all day. Run `ronin triggers poll --run` from cron
or Task Scheduler instead. It polls once, runs what was queued in that process, and exits.

## What you can ask for

| On GitHub | Starts |
|---|---|
| label `ronin:fix`, comment `/ronin fix` or `/ronin implement` | a development run: change, tests, draft PR |
| comment `/ronin bugfix` | reproduce with a failing test, minimal fix, draft PR |
| comment `/ronin test`, `/ronin docs` | tests only, or docs only, as a draft PR |
| comment `/ronin analyze` | a report (risks, hotspots), no changes |
| label `ronin:triage`, comment `/ronin triage` | classification and estimate, drafted as a comment on the issue |
| label `ronin:review`, comment `/ronin review` on a pull request | review comments drafted on the PR |
| comment `/ronin status` | a status report, in Ronin |

Ronin only reads the first non-empty line of a comment. Anything after the command word, on that
line or the lines below, becomes the run's instructions:

```
/ronin fix
Keep the public API unchanged; the timeout belongs in config.
```

A mode's own name also works as a command (`/ronin bug_fix`). Ronin ignores the command when it's
quoted (`> /ronin fix`) or appears mid-sentence. Labels and commands are configurable with
`[triggers.labels]` and `[triggers.commands]`. Setting either one replaces its defaults.

On a pull request, only `review` runs. Ask for other modes on the issue the PR is for.

## Who can trigger a run

By default only you can: the owner of the `github_token`. If someone else comments `/ronin fix`,
even on your public repository, Ronin refuses it and records the refusal.

* `allowed_users = ["me", "a-colleague"]`: add logins.
* `allow_collaborators = true`: also accept people GitHub marks as owner, member or collaborator
  on the comment, and anyone who can add labels (which takes triage access). Member means a member
  of the organization, not necessarily someone with write access to this repository. Be careful
  with this on organization repositories.

## What keeps it safe

* **Drafts only.** A triggered run is a normal run. It ends in a draft PR, or in draft comments
  that wait at the send gate (`ronin drafts approve`). It cannot approve, merge or release anything.
* **Once.** Ronin records every trigger it acts on, and every one it refuses, in the audit log
  under the comment or event id. A restart, a slow poll or an overlapping window never starts the
  same run twice, and editing an old comment never triggers anything.
* **Limits.** At most `max_runs_per_hour` triggered runs per rolling hour (default 4, counted
  across restarts), each capped by `[triggers] max_cost_usd` below `[budget]`. A second request
  for the same issue and mode is refused while one is queued or running.
* **Sensitive areas still stop.** A change to migrations, auth and similar areas still blocks for
  `--allow-sensitive`, which only you can give, at your terminal.
* **Read-only on GitHub.** Polling only reads comments, issue events and issues. Anything Ronin
  says on GitHub is a draft comment through the send gate.
* **Who asked is on record.** The run's timeline says "Triggered by @you with a comment
  `/ronin fix` on you/project#17", and its audit entry carries `requested_by: github:you`.

## Seeing what happened

```sh
ronin triggers check               # what would happen now; changes nothing
ronin triggers poll [--run]        # poll once; queue (and run) what was asked for
ronin tasks timeline you/project#17
ronin audit tail -n 50           # trigger_received / trigger_refused entries, with reasons
```

`ronin triggers check` and `poll` list each request addressed to Ronin as `queued`, `would run`
or `refused`, with the reason.

## Limits

* **Polling, not webhooks.** A trigger waits up to `poll_secs` (60 by default). Each poll costs a
  few GitHub API requests per repository: comments since the last poll, plus one page of issue
  events. A very busy repository polled rarely may need `[triggers.github] max_pages` raised.
* **On the first poll after a start, Ronin looks back `lookback_mins` (60, at most a week).** It doesn't act on
  older requests made while Ronin was off.
* **GitHub only.** GitLab triggers need a GitLab tracker and SCM in Ronin first; neither exists
  yet.
