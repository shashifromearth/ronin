<div align="center">

# Ronin: an open-source autonomous AI software engineer

**Ronin picks up your tickets from Jira, GitHub Issues, Azure DevOps or Linear, writes the code
and tests, and opens a draft pull request for you to review. A human always merges.**

[![CI](https://github.com/shashifromearth/ronin/actions/workflows/ci.yml/badge.svg)](https://github.com/shashifromearth/ronin/actions/workflows/ci.yml)
[![License: MIT](https://img.shields.io/badge/license-MIT-blue.svg)](LICENSE)
![Rust](https://img.shields.io/badge/rust-1.89%2B-orange.svg)
![Platforms](https://img.shields.io/badge/platforms-Windows%20%7C%20macOS%20%7C%20Linux-lightgrey.svg)

[Quick start](#quick-start) ·
[Features](#features) ·
[How it works](#how-it-works) ·
[Safety](#safety-a-human-stays-in-charge) ·
[FAQ](#faq) ·
[Docs](#documentation)

</div>

---

## What is Ronin?

Ronin is a **self-hosted AI coding agent** written in Rust. Point it at a ticket and it does what
a careful engineer does: reads the code, plans the change, edits files, runs your tests and
linters, commits on its own branch and opens a **draft pull request** with a clear summary. It
can also triage tickets, review pull requests, write tests and docs, and answer "what's the
status of…" questions.

Everything Ronin produces is a **draft**. It never merges, never marks a PR ready, and never
sends a message without a person approving it.

Use it from a terminal (`ronin`), from the **Ronin Desktop** app on Windows, macOS and Linux,
from a web dashboard, or from your AI assistant over **MCP**: Claude Code, Claude Desktop,
Cursor, VS Code, Codex CLI or Gemini CLI.

```
Jira · GitHub Issues · Azure DevOps · Linear
   └─▶ task ─▶ queue ─▶ mode (plan · edit · test) ─▶ draft PR / report / draft comment
                                                        └─▶ you: approve · send back · merge
```

## Features

- **Works your backlog.** Pulls tickets from Jira, GitHub Issues, Azure DevOps and Linear and
  turns each into a reviewed, tested draft pull request on GitHub.
- **Eight modes.** Development, bug fix (failing test first), tests, docs, impact analysis, PR
  review, ticket triage and status reports.
- **Bring your own model.** Anthropic Claude, OpenAI, or any OpenAI-compatible server such as
  Ollama, vLLM or LM Studio, so it can run fully on your own computer. A different model per mode
  if you like.
- **Bring your own coding agent.** Hand the edit to Claude Code, OpenAI Codex CLI, Gemini CLI,
  GitHub Copilot CLI or Aider. Ronin keeps the checks, tests, commit and draft PR around it.
- **Follows your team's rules.** Reads `AGENTS.md`, `CLAUDE.md`,
  `.github/copilot-instructions.md`, `.cursorrules` and similar files.
- **Autopilot.** Works through the tasks assigned to you while you are away, within working
  hours and daily cost and task limits, and leaves draft PRs for when you are back.
- **Sleep.** One switch stops all activity until a time you pick, or until you wake it.
- **Plan and schedule.** Start a task now or at a set time, or let Ronin Desktop start tasks at
  daily times.
- **Start from GitHub.** Label an issue `ronin:fix` or comment `/ronin fix`. No webhook or
  public URL needed.
- **Full history.** A timeline for every task: each model call, command, test result, commit
  and approval, plus a tamper-evident audit log.
- **Safe by design.** Budgets, a bounded per-mode contract, no shell, secret redaction, and a
  stop for sensitive areas such as auth, payments and migrations.

## Quick start

### Install

**Windows (PowerShell)**

```powershell
irm https://raw.githubusercontent.com/shashifromearth/ronin/main/install.ps1 | iex
```

**macOS and Linux**

```sh
curl -fsSL https://raw.githubusercontent.com/shashifromearth/ronin/main/install.sh | sh
```

The install scripts download the latest release, check its SHA-256, install one binary into
your user folder (no admin rights needed) and start `ronin setup`.

**From source** (Rust 1.89 or newer):

```sh
git clone https://github.com/shashifromearth/ronin.git
cd ronin
cargo install --locked --path crates/ronin-cli
ronin setup
```

### Set up in one screen

`ronin setup` finds what you already have: your repository, a GitHub CLI or Azure CLI sign-in,
API keys such as `ANTHROPIC_API_KEY` or `OPENAI_API_KEY`, installed coding agents and a local
Ollama. It shows one proposal. Press **Enter** to accept it, or a number to change a line.

### Run your first task

```sh
ronin tasks pull                               # fetch your tickets
ronin run PROJ-42 --mode development --wait    # plan, edit, test, commit, open a draft PR
ronin drafts list                              # anything waiting for your approval
ronin serve --api                              # background worker + dashboard at http://127.0.0.1:7878
```

Want to see it without any accounts? `cargo run -p ronin-examples --example demo` runs offline
with mock services.

## How it works

1. **Pick up a task** from your tracker, the dashboard, Ronin Desktop, a GitHub label or comment,
   or your AI assistant.
2. **Queue it.** Tasks run one at a time per repository, survive restarts, and can wait for a
   start time.
3. **Run a mode.** For code changes Ronin records a test baseline, plans, edits in its own git
   worktree, and runs your build, tests and linters until they pass.
4. **Check the change.** Out-of-scope files are refused, and sensitive areas stop the run for a
   person.
5. **Deliver a draft.** It commits on a `ronin/` branch, pushes, and opens a draft pull request
   with the plan, test results and risks.
6. **You decide.** Approve, send back with a note, or merge. Ronin follows the PR afterwards and
   records what happened.

### Modes

| Mode | What it does | Result |
|------|--------------|--------|
| `development` | Implements a story: plan, edit, test, commit, push | draft PR |
| `bug_fix` | Writes a failing test that reproduces the bug, then fixes it | draft PR (`fix:`) |
| `tester` | Adds tests for existing behaviour and hands real bugs to `bug_fix` | draft PR (`test:`) |
| `docs` | Updates README files and guides to match the code | draft PR (`docs:`) |
| `analysis` | Risk and impact report: hotspots, dependencies, open questions | `analysis.md` |
| `review` | Reviews a pull request or branch, with comments checked against the diff | draft PR comment |
| `triage` | Suggests type, priority, labels, owner and likely duplicates | draft ticket comment |
| `status_reporter` | Answers "what's the status of…" with evidence | draft status card |

## Ronin Desktop

A desktop app (Tauri 2) for the people who use Ronin every day:

- **Today**: your assigned tasks, one click to start them now or later, and what is waiting
  for review.
- **Task**: one task, live, with a **Stop** button and "That's not what the task means".
- **Reviewer view**: Ronin's finished work one package at a time: risk, the file to look at
  first, test results, then **Approve** or **Send back**.
- **History**: every task and its full timeline.
- **Settings**: sign-ins, daily start times, **Autopilot**, safety rules, and a **Sleep**
  switch.

Build and run it from [`desktop/`](desktop/README.md).

## Use Ronin from your AI assistant (MCP)

`ronin mcp` serves Ronin over the **Model Context Protocol**. Ask about a ticket, hand Ronin a task
while you keep coding, or ask why a run stopped, all without leaving your assistant.

```sh
claude mcp add ronin -- ronin mcp          # Claude Code; setup for other clients is in docs/mcp.md
```

An assistant can read and start runs, but it cannot approve, send or merge anything.
Details: [docs/mcp.md](docs/mcp.md).

## Autopilot and Sleep

```sh
ronin autopilot on --every 30m --hours 08:00-20:00 --weekdays   # work through assigned tasks
ronin autopilot status                                          # what it did so far
ronin sleep --until 09:00                                       # nothing starts until 09:00
ronin wake
```

Autopilot picks the open tasks assigned to you (skipping any labelled `ronin-skip`), one at a
time, within daily task and cost limits. It pauses after repeated failures. Sleep always wins:
while Ronin sleeps, Autopilot waits. Details: [docs/autopilot.md](docs/autopilot.md).

## Safety: a human stays in charge

- Pull requests are always **drafts**. Only a person marks them ready or merges.
- Messages (Slack, ticket and PR comments) wait as drafts until a person approves the exact text.
- Ronin pushes only to its own `ronin/` branches and never force-pushes.
- Each mode has a contract. For example, `tester` may change only test files, and `review` and
  `triage` cannot write at all.
- Changes to auth, payments, migrations, CI secrets or public APIs **stop and ask** a person.
- Commands run without a shell, in a scrubbed environment, inside the task's own worktree.
- Every run has a budget (tokens, dollars, steps, time), checked **before** each model call.
- Secrets never live in config files and are redacted from prompts, logs and PRs.
- An append-only, hash-chained audit log records every action (`ronin audit verify`).

The full list of guarantees, where each is enforced, and the known limits: [SAFETY.md](SAFETY.md).

## FAQ

**Is Ronin free and open source?**
Yes. Ronin is MIT-licensed. You pay only for the model you choose, and a local model through
Ollama costs nothing.

**Does my code leave my computer?**
Only to the model provider you configure. With a local model (Ollama, LM Studio, vLLM)
everything stays on your machine. Prompts are redacted before they are sent, and tracing never
exports prompts or diffs.

**Will it merge or deploy anything by itself?**
No. Ronin opens draft pull requests and drafts messages. A person approves, marks ready and
merges.

**Which issue trackers and code hosts does it support?**
Jira, GitHub Issues, Azure DevOps and Linear for tickets; GitHub for pull requests; Slack for
messages.

**Which models and coding agents work with it?**
Anthropic Claude, OpenAI and any OpenAI-compatible server (Ollama, vLLM, LM Studio). For the
code edit itself, Claude Code, Codex CLI, Gemini CLI, GitHub Copilot CLI or Aider. See
[docs/coding-agents.md](docs/coding-agents.md).

**How is Ronin different from a coding assistant in my editor?**
An editor assistant helps while you type. Ronin works a ticket end to end on its own, in its
own git worktree, verifies the result with your tests and delivers a reviewable draft PR, while
you work on something else.

**Can it run 24/7 or while I'm away?**
Yes. `ronin serve` runs as a background worker, and Autopilot works through your assigned tasks
within the limits you set. Sleep pauses everything when you want quiet.

**What does it need?**
Windows, macOS or Linux; git; a model (an API key or a local Ollama); and, for pull requests, a
GitHub sign-in. Docker is not required.

## Documentation

| Guide | What's in it |
|-------|--------------|
| [Install and setup](docs/install.md) | Install scripts, `ronin setup`, upgrading, releasing |
| [Command reference](docs/commands.md) | Every `ronin` command, global flags, tracing and exit codes |
| [Models and coding agents](docs/coding-agents.md) | Claude, OpenAI, Ollama; Claude Code, Codex, Gemini, Copilot, Aider |
| [Autopilot and Sleep](docs/autopilot.md) | Working hours, limits, the report, sleep and wake |
| [History and timelines](docs/history.md) | Task history, timelines, planned runs, live events |
| [GitHub triggers](docs/triggers.md) | Start runs from labels and `/ronin` comments |
| [MCP server](docs/mcp.md) | Ronin as tools for your AI assistant |
| [Architecture](docs/architecture.md) | Crates, the run lifecycle, persistence |
| [Safety model](SAFETY.md) | Every guarantee, where it is enforced, known limits |
| [Operating contract](System.md) | The rules every mode follows |
| [Configuration](config.toml) | Every setting, commented. Secrets go in [`.env.example`](.env.example) |

## Contributing

Issues and pull requests are welcome. Read [CONTRIBUTING.md](CONTRIBUTING.md) for the build,
test and style checks. To report a security problem, see [SECURITY.md](SECURITY.md).

## License

[MIT](LICENSE) © shashifromearth

<sub>Keywords: autonomous software engineer, AI software engineer, AI coding agent, open-source
Devin alternative, self-hosted AI developer, Jira to pull request automation, GitHub Issues
automation, AI code review, AI bug fixing, AI test generation, Claude Code, OpenAI Codex, Gemini
CLI, GitHub Copilot CLI, Aider, Ollama, Model Context Protocol (MCP), Rust.</sub>
