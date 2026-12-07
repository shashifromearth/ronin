# Ronin Desktop

The window onto Ronin for the people who use it every day:

- **Today** (operators): the tasks assigned to you, one click to start them or plan them for
  later (today, tomorrow or a date, at a time), what is planned, Ronin's replies to post, and
  what is with your reviewer. A line says when Ronin is asleep or on Autopilot, and after
  Autopilot is turned off, what it did.
- **Task**: one task, live. The six steps with what Ronin did in each, what it understood the
  task to mean, **Stop**, and **That's not what the task means** (stops the run and starts again
  with your words).
- **Reviewer view** (reviewers): Ronin's finished work, one package at a time. The risk and why,
  the file to look at first, the checks before and after the change, the files, and Ronin's own
  notes. **Approve** marks the draft PR ready for review under your name (Ronin never merges);
  **Send back** has Ronin work on it again with your note. Keys: `J` `K` next and previous, `A`
  approve, `R` send back, `O` open the PR. The next package opens by itself.
- **History**: every task Ronin worked on, and each one's timeline. Filter by Changes, Checks,
  People, or what the coding agent did; show technical detail; copy it all as text; and see
  Ronin's audit log checked end to end.
- **Settings**: sign-ins and tokens (GitHub, Jira, Azure DevOps, Linear, Slack, model keys),
  optional parts on and off, your name in the trackers and your role, **daily start times**
  (say 11:00, 13:00 and 15:00 on weekdays: Ronin fetches tasks and starts the next ready one,
  unless it is still on one of yours), **Autopilot** (below), and the safety rules. **Sleep** is
  at the top of every Settings tab.
- **Setup**: on a first launch (no `config.toml` yet), what Ronin found on this computer, your
  name and role, and one **Start Ronin** button. Anything missing can wait for Settings.

It is a [Tauri 2](https://tauri.app) app. The window is plain HTML, CSS and JavaScript (`ui/`,
one file per screen); everything else is Rust (`src/`).

## How it works

- On start it looks for `ronin` (`RONIN_BIN`, next to the app, the installer's folder
  `%LOCALAPPDATA%\Programs\ronin`, then `PATH`). With no `config.toml` in Ronin's config folder it
  shows Setup, from `ronin --json setup --detect` (reads only). Otherwise it starts Ronin's own
  engine, `ronin serve --api`, on a free port on 127.0.0.1 with a fresh random API token. The
  engine reads your usual `config.toml`, so runs, drafts, the send gate and the audit log are
  exactly the CLI's. Its output goes to `desktop-engine.log` in Ronin's config folder.
- Today, Task, Reviewer view and History read Ronin's API (`/api/tasks`, `/api/runs`,
  `/api/drafts`, `/api/history`, `/api/tasks/{key}/timeline`, `/api/audit/verify`). Approve
  calls `POST /api/prs/ready`, which records the approval in the audit log like
  `ronin pr mark-ready`.
- **Nothing waits on a timer.** The app follows Ronin's `/api/events` stream and redraws the
  screen on show when something changes (many changes at once become one redraw). Asking on its
  own is only the fallback: every 30 seconds while Ronin is heard, every 3 with an older Ronin.
- **Built to stay on all day.** Ronin and everything it starts (the coding agent, builds, tests)
  run at below-normal priority, so the computer stays responsive while it works. If the engine
  stops on its own, the app starts it again after 2 seconds, then 4, 8… up to a minute; queued
  tasks stay queued and a run cut off mid-way is picked up again. The engine holds a pipe from
  the app (`ronin serve --exit-with-stdin`), so if the app crashes the engine stops cleanly too.
  The log of the engine before a restart is kept as `desktop-engine.previous.log`.
- Settings never edits files itself: it reads `ronin --json status` and `ronin --json setup
  --detect`, and changes things with `ronin secrets set` (the token goes to Ronin's stdin and is
  never kept or shown), `ronin enable` / `ronin disable`, and the GitHub or Azure CLI's own
  browser sign-in. Ronin restarts its engine after a change. It doesn't switch Ronin's Claude Code
  registration (`ronin enable mcp` in a terminal).
- **The job is picked for you** from the task: a `docs` label means Write docs, `tests` means
  Add checks, a `question` label or a title ending in `?` means Answer a question (read-only),
  a bug means Fix a bug, anything else Make a change.
- **Start later** queues the task in Ronin with a start time (`start_at`), so the plan lives in
  Ronin's own queue: it shows under Planned, survives restarts, and starts as soon as Ronin is
  back if the computer was off at the time. **Change** moves it (or starts it now), **Don't
  schedule** cancels it before it starts. A stuck task can be tried again later the same way.
  Daily start times, your name and role are kept in `desktop.json` next to `config.toml`.
  Closing the window keeps Ronin running in the tray; the computer must be on. Quit from the
  tray icon stops the engine too.
- **Autopilot** (Settings → Autopilot) asks how often to check for tasks (15 minutes to
  3 hours, or any number of minutes up to 12 hours; it also checks right after each task), when it
  may work (around the clock, or between two times, and Monday to Friday only), until when (until
  you turn it off, or a date), limits (tasks and cost a day, only one label), and whether Windows
  should start Ronin when you sign in. While it is on, the tab shows what it is doing, how much of
  today's limits it has used and what it has done so far, with **Change settings** and **Turn
  off**; Today and the sidebar say *Autopilot on*. **Turn off** lets the current task finish or
  stops it, then shows **While Autopilot was on** (in the tab and on Today, until dismissed): the
  drafts ready for review (with links), what needs you, and what it left alone and why. The work itself is done by Ronin's engine (`/api/autopilot`), so `ronin
  autopilot on` in a terminal shows up here too. While it is on, the app keeps the computer
  awake (not the screen) and daily start times wait; a closed laptop lid still sleeps unless
  Windows is set to do nothing when the lid closes.
- **Sleep** (the switch at the top of Settings) asks when to wake (tomorrow or today at a time,
  a date, or until you wake it) and, if Ronin is working, whether to let that task finish or stop
  it now (it goes back to the queue and carries on after waking). While asleep nothing starts,
  Autopilot included; Today, the sidebar and the tray icon say until when, and a task you start
  is queued for when Ronin wakes. **Wake up now** ends it. Sleep is kept by Ronin's engine
  (`/api/sleep`), so it holds across restarts and `ronin sleep` in a terminal shows up here too.
- **Start at sign-in** (Settings → Schedule, or the Autopilot form) adds Ronin to Windows'
  startup list for your user (`HKCU\...\CurrentVersion\Run`, `"Ronin Desktop.exe" --autostart`):
  it starts in the tray, window hidden.
- If Ronin isn't installed, or its engine won't start, every screen shows sample data and says
  why. Nothing in sample mode reaches GitHub. `RONIN_DESKTOP_SAMPLE=1` forces sample mode;
  `RONIN_DESKTOP_SAMPLE=setup` shows the sample Setup.

## Build and run

```powershell
cd desktop
cargo run                 # development build, opens the window
cargo test                # screen, scheduling, settings and API logic
cargo build --release     # the app alone, no installer: target/release/ronin-desktop.exe
cargo tauri build         # Windows installer (NSIS), per-user, under target/release/bundle
cargo run -- --print today     # no window: start the engine, print a screen as JSON, stop
cargo run -- --print review    # also: history, settings
```

This folder is its own Cargo workspace, so Tauri never enters the CLI's build. Needs WebView2
(built into Windows 10 and 11) and the Tauri CLI only for `cargo tauri build`. Approving from
the Reviewer view and the Setup and Settings screens need a `ronin` built from this repository
(they use `POST /api/prs/ready` and `ronin setup --detect`); an older one says so.

## Not yet

Choosing a project for a task the tracker doesn't map, notifications (say, when Autopilot
pauses), keeping the computer awake for planned tasks outside Autopilot, and saving the coding agent's full conversation for History are next.
