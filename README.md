# Ronin

An autonomous software engineer that works your tickets and **drafts** everything: branches,
draft pull requests, status updates. A human merges, promotes and sends.

```
Jira | Azure DevOps | GitHub Issues | Linear
        ─▶ task ─▶ queue (one run per repo at a time) ─▶ mode ─▶ draft PR / report / draft comment
                                                                  │
                                         human: approve / reject / send / mark ready / merge
```

## Quick start (no Docker needed)

```sh
curl -fsSL https://raw.githubusercontent.com/your-org/ronin/main/install.sh | sh     # Linux, macOS
irm https://raw.githubusercontent.com/your-org/ronin/main/install.ps1 | iex          # Windows
```

The scripts verify the download's SHA-256, install one binary into your user folder (no admin
rights) and start `ronin setup`. Setup finds your repository, your GitHub CLI or Azure CLI
sign-in, API keys you already have (`ANTHROPIC_API_KEY`, `OPENAI_API_KEY`), coding agents and a
local Ollama. It shows the proposal on one screen: press Enter to accept it, or a number to
change that line. It asks only for what it could not find. From source:
`cargo install --locked --path crates/ronin-cli`, then `ronin setup`.

```powershell
ronin setup                                 # one screen, Enter accepts; --yes for no questions
ronin status                                # what this install uses; `ronin enable <part>` to add one
ronin tasks pull
ronin run PROJ-42 --mode development --wait # plan, edit, verify, commit, push, draft PR
ronin drafts list                           # anything waiting for you
ronin serve --api                           # queue worker + dashboard at http://127.0.0.1:7878
ronin tui                                   # or review in the terminal
```

See it work offline with mocks: `cargo run -p ronin-examples --example demo`.

## Modes

| Mode | Does | Produces | Writes |
|------|------|----------|--------|
| `development` | Implements a story: plan, edit, verify, commit, push. | draft PR | code, tests, docs |
| `bug_fix` | Writes a failing test that reproduces the bug first, then fixes it. Stops and asks if it cannot reproduce. | draft PR (`fix:`) | code, tests |
| `tester` | Adds tests for existing behaviour; runs `coverage` if configured. Hands a real bug it finds to `bug_fix` instead of fixing it. | draft PR (`test:`) | tests only |
| `docs` | Updates README, guides and other documentation files to match the code. | draft PR (`docs:`) | documentation files only |
| `analysis` | Risk and impact report grounded in the code: hotspots (git churn), dependencies, open questions. | `analysis.md`/`.json` | nothing |
| `review` | Reviews a PR (`--ask owner/name#17`, a linked PR, or the newest open one) or a branch (`--ask "branch feature/x"`). Comments are checked against the diff. | `review.md`, draft PR comment | nothing |
| `triage` | Proposes type, priority, points, labels, owner team and likely duplicates. Never assigns or closes. | `triage.md`, draft ticket comment | nothing |
| `status_reporter` | Answers "what's the status of…" from runs, PRs, checks and memory, with evidence. | status card draft | nothing |

Every draft (PR comment, Jira comment, Slack card) waits in `ronin drafts list` for your approval.

## Models, coding agents and your team's conventions

* **Models.** `[llm.openai]` (OpenAI or any compatible server: vLLM, LM Studio, Ollama) and
  `[llm.anthropic]` (Claude, native Messages API) can be configured side by side. `provider`
  picks the default, `embeddings` who embeds memories (Claude has no embeddings API, so a
  Claude-only install recalls memories by keyword), and `[llm.modes]` a model per mode, for
  example a fast model for triage and a strong one for review:
  `triage = "anthropic:claude-haiku-5-5"`. Claude requests run with `effort = "high"` and
  server-side refusal fallbacks (`refusal_fallback = true`) unless you change them.
* **Bring your own coding agent.** Set `[modes.development] engine` to one of the agents below
  and add its `[agents.<name>]` section (the template has commented examples). Development,
  BugFix, Tester and Docs then hand the edit itself to that agent, and Ronin keeps everything
  around it: the baseline, BugFix's failing-test gate, the mode contract and sensitive-area
  checks on the real diff, its own full verification with findings sent back to the agent, the
  commit, the push and the draft PR. Every agent gets a scrubbed environment (a provider key only
  when you configure one), no web or MCP tools, and a time cap; `ronin config check` shows
  whether each is installed and which version.

  | `engine` | Runs | Signs in with | How it is held in |
  |---|---|---|---|
  | `claude_code` | `claude -p` | your login, or `anthropic_api_key` | `dontAsk` permissions: file tools, read-only git, the verification commands; turn and cost caps; optional sandbox |
  | `codex` | `codex exec` | your `codex login`, or `openai_api_key` | `--sandbox workspace-write` with no network, approvals off, your own Codex config and rules ignored |
  | `gemini` | `gemini -p` | your login, or `gemini_api_key` | a deny-by-default policy: file tools, read-only git, the verification commands; turn cap; optional `sandbox` |
  | `copilot` | `copilot -p` | your `copilot login`, or `copilot_github_token` (fine-grained, "Copilot Requests" only) | file tools and the shell only; `write`, read-only git and the verification commands allowed, everything else refused; no URLs, no built-in or repo MCP servers |
  | `aider` | `aider --message-file` | `keys = ["anthropic"]` / `["openai"]` | edits files only: no commits, no shell commands, no URL fetching; refuses repos whose `.env` / `.aider.*` could redirect its key |

  Codex, Gemini CLI and Copilot CLI report no cost: set `pricing` in their section to charge
  their runs to the budget from the tokens they report (Copilot CLI's JSON output is not
  documented, so its tokens are read where the CLI gives them, and a run without them costs 0).
  Codex and Gemini read `AGENTS.md` / `GEMINI.md` themselves, Copilot CLI `AGENTS.md`, `CLAUDE.md`
  and `.github/copilot-instructions.md`; Ronin passes the other instruction files in the prompt.
* **Instruction files.** Both engines follow the conventions your team already keeps for coding
  agents: `AGENTS.md`, `CLAUDE.md`, `.github/copilot-instructions.md`, `GEMINI.md`,
  `.cursorrules`, `.windsurfrules`, `.clinerules` and the rule folders (`.cursor/rules/`,
  `.github/instructions/`…). They shape style, never what a mode may do.

## Ronin in your AI assistant (MCP)

`ronin mcp` serves Ronin over the Model Context Protocol, so the assistant you already use
(Claude Code, Claude Desktop, Cursor, VS Code, Codex CLI, Gemini CLI) can work with it in the
same conversation. Ask about a ticket without opening the tracker. Hand Ronin the ticket you
don't want to do, while you keep working in your own checkout. Ask why a run stopped and get
the timeline's answer. Search what Ronin learned from past pull requests before touching an
unfamiliar area.

```sh
claude mcp add ronin -- ronin --config /path/to/config.toml mcp      # Claude Code
```

Runs started this way are ordinary Ronin runs: in Ronin's own worktree, verified by the
project's tests, ending in a draft pull request, capped by `[budget]` and `[mcp] max_cost_usd`,
and recorded in the audit log under the assistant's name. There is no tool to approve or send a
draft, approve a sensitive change or merge; `--read-only` offers only reads. Setup for every
client, the tools and the protocol details: [docs/mcp.md](docs/mcp.md).

## Start Ronin from GitHub (triggers)

Label an issue `ronin:fix` or comment `/ronin fix` on it (`/ronin triage`, `/ronin review` on a
pull request…), and `ronin serve` picks it up: the same run as `ronin run`, ending in a draft PR.
Ronin polls, so it needs no public URL or webhook, and works from a laptop.

```toml
[triggers.github]           # with [trackers.github] and the github_token secret
```

Only you (the token's owner) may trigger runs unless you allow others. Each comment or label is
acted on once, with an hourly limit and a cost cap; refusals are recorded. `ronin triggers check`
shows what would run and why; `ronin triggers poll --run` works from cron without `ronin serve`.
Details: [docs/triggers.md](docs/triggers.md).

## Task timelines and history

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

## Docs

* [SAFETY.md](SAFETY.md): what Ronin will never do on its own, where that is enforced, and the known limits.
* [docs/install.md](docs/install.md): install scripts, `ronin setup`, upgrading, releasing.
* [docs/architecture.md](docs/architecture.md): crates, run lifecycle, persistence, status.
* [docs/mcp.md](docs/mcp.md): Ronin as tools for your AI assistant: setup, tools, safety.
* [docs/triggers.md](docs/triggers.md): start runs from GitHub labels and `/ronin` comments.
* [System.md](System.md): the operating contract every mode follows.
* [config.toml](config.toml): every setting, commented. Secrets: [.env.example](.env.example).

## Commands

| | |
|---|---|
| `ronin setup`, `ronin init` | guided first run; or the full commented config template |
| `ronin status`, `ronin enable <part>`, `ronin disable <part>` | what this install uses and where each key comes from; switch an optional part (prs, triggers, slack, gh-login, az-login, mcp, claude-code, codex, gemini, copilot, aider) |
| `ronin run KEY --mode <mode> [--ask] [--reply-to slack:#eng] [--dry-run] [--wait] [--allow-sensitive] [--budget-usd N]` | queue or run work |
| `ronin runs list\|show\|cancel\|requeue` | follow work; IDs can be abbreviated |
| `ronin drafts list\|show\|approve [--send]\|reject\|send` | the human gate |
| `ronin pr mark-ready <url>`, `ronin pr sync` | promote a draft PR; record what happened to Ronin's PRs |
| `ronin tasks pull\|list\|show [--tracker jira\|azure_devops\|github\|linear]` | tracker sync |
| `ronin tasks history [-q text] [--outcome] [--mode] [--since 7d] [--all]`, `ronin tasks timeline KEY` | how work went |
| `ronin audit verify\|tail [-f]` | the hash-chained audit log |
| `ronin serve [--api] [--bind]`, `ronin tui` | long-running surfaces |
| `ronin mcp [--read-only]` | Ronin as MCP tools for your AI assistant (stdio) |
| `ronin triggers check`, `ronin triggers poll [--run]` | GitHub labels and `/ronin` comments: what would run, or poll once |
| `--send-policy draft_only\|allow_list\|autonomous`, `--otlp-endpoint URL`, `--json`, `-v` | global flags |

Tracing: `--otlp-endpoint http://localhost:4318` (or `OTEL_EXPORTER_OTLP_ENDPOINT`) exports each
run as an OpenTelemetry trace (model calls with tokens and cost, commands, git host calls, drafts)
to Jaeger, Tempo, Honeycomb or any OTLP/HTTP collector. Prompts and diffs are never exported.

Exit codes: 0 ok, 1 error, 2 usage, 3 run blocked, 4 run failed, 5 cancelled, 130 interrupted.
