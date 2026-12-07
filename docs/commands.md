# Command reference

Every `ronin` command. Run `ronin <command> --help` for all flags.

| | |
|---|---|
| `ronin setup`, `ronin init` | guided first run; or the full commented config template |
| `ronin status`, `ronin enable <part>`, `ronin disable <part>` | what this install uses and where each key comes from; switch an optional part (prs, triggers, slack, gh-login, az-login, mcp, claude-code, codex, gemini, copilot, aider) |
| `ronin run KEY --mode <mode> [--ask] [--reply-to slack:#eng] [--dry-run] [--wait] [--at 15:00] [--allow-sensitive] [--budget-usd N]` | queue or run work (`--at`: start no earlier than then) |
| `ronin runs list\|show\|cancel\|requeue` | follow work; IDs can be abbreviated |
| `ronin autopilot on [--every 30m] [--until TIME] [--hours 08:00-20:00] [--weekdays] [--max-tasks N] [--max-cost USD] [--only-label L]`, `ronin autopilot off [--stop-current]`, `ronin autopilot status` | work through your assigned tasks while you're away (draft PRs only) |
| `ronin sleep [--until 09:00] [--stop-current]`, `ronin wake` | nothing starts and nothing is polled until Ronin wakes |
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

---

[Back to the README](../README.md)
