# Ronin in your AI assistant (MCP)

`ronin mcp` turns Ronin into a set of tools for the assistant you already work with: Claude
Code, Claude Desktop, Cursor, VS Code, Codex CLI, Gemini CLI, or any other client that speaks the
Model Context Protocol. It runs on your machine, as you, with your Ronin config.

## Why a developer would want this

Ronin on its own is something you go to: a terminal command, a dashboard. Your assistant is where
you already are. With the MCP server, the two meet in one conversation.

* **Ask about a ticket without leaving the editor.** "What's PROJ-42 about, and has anyone touched
  it?" The assistant reads the ticket, its acceptance criteria and what Ronin has done on it, so
  you don't switch to Jira and the dashboard to find out.
* **Hand off the ticket you don't want to do, keep the one you do.** "Ronin, take PROJ-51 while I
  finish this refactor." Ronin works in its own git worktree, never in your checkout. It runs the
  project's own tests, and you get a draft pull request back. Your branch, your working tree and
  your flow are untouched.
* **Find out why a run stopped, in one question.** "Why did Ronin's run on PROJ-42 stop?" The
  assistant reads the timeline: which phase took the time, which test stage failed with what
  counts, whether it is blocked on a sensitive area. It can open the verification report or the
  agent's final message.
* **Borrow Ronin's memory of the codebase.** "How did we handle rate limits before?" Ronin has
  remembered merged pull requests, earlier runs and their reasoning. Your assistant can search
  that before it changes an unfamiliar area, and so can you.
* **Review before you push.** `start_run` with mode `review` and ask `branch feature/x` gets
  Ronin's review of your branch as drafted comments you read in the conversation.
* **Plan the morning.** "Pull my open tickets and tell me which ones Ronin could take." The
  assistant lists them (`refresh: true` with your tracker query), reads the small ones, and starts
  dry runs to see Ronin's plan before anything is changed.
* **One budget, one audit trail.** A run your assistant starts is the same run as
  `ronin run …`. It is capped by your `[budget]` (and `[mcp] max_cost_usd`), shows up in
  `ronin tasks timeline` and the dashboard, and its audit entry names the assistant that asked
  for it (`requested_by: mcp:claude-code`).

What it does not do is take your decisions. There is no tool to approve or send a draft, approve
a change to a sensitive area, or merge. Those stay with you, in the CLI, TUI or dashboard.

## Set it up

Install and configure Ronin first (`ronin init`, `ronin secrets set …`, `ronin config check`).
Then register `ronin mcp` with your client. Give the config file's full path, because clients
start servers in a directory of their choosing. Either pass `--config` or set `RONIN_CONFIG`.

**Claude Code**

```sh
claude mcp add ronin -- ronin --config /home/you/work/config.toml mcp
# add --scope user to have it in every project; add --read-only after `mcp` to offer reads only
```

**Claude Desktop, Cursor (`~/.cursor/mcp.json` or `.cursor/mcp.json`), Gemini CLI
(`~/.gemini/settings.json`)**

```json
{
  "mcpServers": {
    "ronin": { "command": "ronin", "args": ["--config", "/home/you/work/config.toml", "mcp"] }
  }
}
```

**VS Code (`.vscode/mcp.json`)**

```json
{
  "servers": {
    "ronin": { "type": "stdio", "command": "ronin", "args": ["--config", "/home/you/work/config.toml", "mcp"] }
  }
}
```

**Codex CLI (`~/.codex/config.toml`)**

```toml
[mcp_servers.ronin]
command = "ronin"
args = ["--config", "/home/you/work/config.toml", "mcp"]
```

Client config formats change. If one of these doesn't load, check that client's MCP docs: the
command is always `ronin`, and the arguments are always `--config <path> mcp`. Secrets come from
Ronin's own sources (OS keyring, `RONIN_*` variables, the `.env` next to the config), never from
the client's config.

Then ask your assistant something like "use Ronin to show me PROJ-42".

## The tools

| Tool | Does | Changes anything |
|---|---|---|
| `status` | Trackers and coding agents configured, send policy, runs by state, drafts waiting for you | no |
| `list_tasks` | Tickets Ronin knows; `refresh: true` pulls from the tracker (assignee, status, raw tracker query) | local cache only |
| `get_task` | One ticket in full, plus what Ronin has done on it | local cache only |
| `task_timeline` | Every step Ronin took on a ticket: phases, commands and test stages, commits, PR, drafts | no |
| `task_history` | Tickets Ronin worked on, with outcome, time and cost | no |
| `list_runs`, `get_run` | Runs, and one run's status card, steps, artifacts and drafts, with what to do when blocked | no |
| `get_artifact` | A run's plan, verification report, agent report, review… in full | no |
| `list_drafts`, `get_draft` | What Ronin drafted. Approving stays with you | no |
| `search_memory` | What Ronin learned from past work in the codebase | no |
| `start_run` | Hands a ticket to Ronin in any mode, optionally as a dry run; waits up to `wait_secs` with progress | yes: a run, capped |
| `cancel_run` | Stops a queued or running run | yes |

`ronin mcp --read-only` (or `[mcp] read_only = true`) offers only the tools that change nothing.

## How runs started from an assistant behave

* `start_run` returns at once unless you pass `wait_secs` (capped by `[mcp] max_wait_secs`, 600 by
  default). While it waits it sends MCP progress notifications, one per new step. Long runs are
  best followed with `get_run`.
* The run executes inside the `ronin mcp` process. If the client quits mid-run, the run stops at
  its next step and goes back to the queue. `ronin serve` resumes it, or start it again.
  `run_here: false` leaves it queued for `ronin serve` from the start.
* Budget: `[budget]` applies, then `[mcp] max_cost_usd`, then the call's own `max_cost_usd`.
  Each can only lower the cap.
* A run that needs you (a sensitive area, an unclear ticket) ends `blocked`. `get_run` tells the
  assistant what you have to do; for a sensitive area that is
  `ronin run KEY --mode M --allow-sensitive --wait`, typed by you.
* Agents Ronin runs as its engine are started without your MCP servers (Claude Code with
  `--strict-mcp-config`, Codex ignoring your user config, Gemini CLI with no allowed MCP server),
  so a run never calls back into Ronin or your other tools.

## Protocol notes

MCP over stdio: newline-delimited JSON-RPC 2.0, no batches. Versions 2025-11-25, 2025-06-18,
2025-03-26 and 2024-11-05 are negotiated in `initialize` (`structuredContent` from 2025-06-18 on).
Supported: `initialize`, `ping`, `tools/list`, `tools/call`, `notifications/cancelled` (stops the
wait; the run keeps going), progress notifications. Not yet: resources, prompts, and the
2026-07-28 revision without `initialize`. stdout carries only protocol messages; logs go to
stderr (`-v` for more).
