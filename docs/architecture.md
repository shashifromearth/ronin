# Ronin architecture

Ronin is one binary (`ronin`) on top of a Cargo workspace of small crates. Each crate owns one
concern; they meet only through the traits and types in `ronin-core`.

```
                         ┌────────────┐  ┌────────────┐  ┌────────────┐
   surfaces              │ ronin-cli  │  │ ronin-api  │  │ ronin-tui  │
                         │ (binary)   │  │ axum + UI  │  │ ratatui    │
                         └─────┬──────┘  └─────┬──────┘  └─────┬──────┘
                               └───────────────┼───────────────┘
                                        ┌──────▼──────┐
   orchestration                        │  scheduler  │  lanes, claims, retries, recovery
                                        └──────┬──────┘
                                        ┌──────▼──────┐
   behaviour                            │ ronin-modes │  write: development, bug_fix,
                                        └──────┬──────┘  tester, docs · read-only:
                                        ┌──────▼──────┐  analysis, review, triage, status
   the chokepoint                       │ RunContext  │  capabilities · budget · breakers ·
                                        │ (ronin-core)│  redaction · send gate · audit · journal
                                        └──────┬──────┘
          ┌──────────────┬─────────────┬───────┴──────┬──────────────┬─────────────┐
   ┌──────▼─────┐ ┌──────▼─────┐ ┌─────▼──────┐ ┌─────▼──────┐ ┌─────▼──────┐ ┌────▼──────┐
   │ trackers   │ │ scm        │ │ llm        │ │ comm       │ │ memory     │ │ workspace │
   │ Jira, ADO, │ │ LocalGit   │ │ OpenAI,    │ │ Slack, PR, │ │ store +    │ │ files and │
   │ GH, Linear │ │ GitHub     │ │ Claude;    │ │ Jira comm. │ │ hybrid RAG │ │ commands  │
   │            │ │            │ │ agents:    │ │            │ │            │ │           │
   │            │ │            │ │ Claude Code│ │            │ │            │ │           │
   │            │ │            │ │ Codex,     │ │            │ │            │ │           │
   │            │ │            │ │ Gemini,    │ │            │ │            │ │           │
   │            │ │            │ │ Copilot,   │ │            │ │            │ │           │
   │            │ │            │ │ Aider      │ │            │ │            │ │           │
   └────────────┘ └────────────┘ └────────────┘ └────────────┘ └────────────┘ └───────────┘
                         (ronin-http: shared HTTP client, retries, rate limits)
```

## Crates

| Crate | Owns |
|-------|------|
| `ronin-core` | Domain types (`Task`, `Run`, `Step`, `Draft`, `Artifact`, audit entries), the provider traits, `Services`, `RunContext`, the send gate, budgets, circuit breakers, redaction, sensitive-change rules, the local workspace. `mock` feature: in-memory providers for tests and the demo. |
| `ronin-http` | One `reqwest` client for every REST provider: auth, timeouts, retry with backoff on 429/5xx, `Retry-After` and `x-ratelimit-reset`, same-host pagination, error detail extraction. |
| `ronin-trackers` | `JiraTracker` (Cloud v3 and Data Center v2: JQL, ADF → Markdown), `AzureDevOpsTracker` (WIQL, HTML → Markdown, acceptance criteria field), `GitHubIssuesTracker` (REST, pull requests filtered out), `LinearTracker` (GraphQL). All map into the same `Task` and resolve its repository (field → label → component → project → default). `GitHubTriggers`: a read-only `TriggerSource` reporting new issue comments and label events. |
| `ronin-scm` | `LocalGit` (worktrees, diffs, commits, pushes, branch compares and file churn through the real `git`, scrubbed environment) and `GitHubScm` (draft PRs, PR diffs, checks, reviews, mark-ready via GraphQL). |
| `ronin-llm` | `OpenAiLlm` (Chat Completions with tools and JSON mode, embeddings with batching), `AnthropicLlm` (Claude Messages API: adaptive effort, structured outputs, prompt caching, server-side refusal fallback) and `LlmRouter` (several providers behind one, `provider:model` routing, a separate embedder). Priced per model from config; unpriced models are refused unless allowed. |
| `ronin-agents` | External coding agents behind `CodingAgent`, each run headless in the task worktree with a scrubbed environment, private run files outside it and a hard timeout: `ClaudeCodeAgent` (`claude -p`, `dontAsk` permissions limited to file tools, read-only git and the verification commands, optional sandbox, turn and cost caps), `CodexAgent` (`codex exec` in its no-network workspace sandbox), `GeminiAgent` (`gemini -p` under a deny-by-default admin policy), `CopilotAgent` (`copilot -p` with only file and shell tools, `--allow-tool` for writes, read-only git and the verification commands, no URLs or MCP servers) and `AiderAgent` (`aider --message-file`, edits only). `common` holds the shared runner, report extraction and cost estimates. |
| `ronin-mcp` | `McpServer`: Ronin as Model Context Protocol tools over stdio for the developer's own assistant (tickets, timelines, runs, artifacts, drafts read-only, memory search, `start_run`, `cancel_run`). Hand-rolled JSON-RPC (versions 2024-11-05 to 2025-11-25); runs go through the same `Scheduler`, so budgets, gates, redaction and audit apply unchanged. |
| `ronin-comm` | `SlackComm` (Markdown → mrkdwn at compose time, so the approval fingerprint covers the exact text that is sent), `GitHubComments` (PR and issue comments), `JiraComments` (ADF on Cloud, plain text on Data Center). |
| `ronin-memory` | Hybrid recall (dense vectors + BM25, fused with RRF), chunking, `FileStore`/`FileIndex` (local), `MongoNoSql` and `QdrantMemory` (features `mongo`, `qdrant`). |
| `ronin-modes` | The agent modes. A mode sees only `RunContext`. Development, BugFix, Tester and Docs share one plan → edit → verify loop with per-mode prompts and contracts, on the built-in engine or a coding agent; Analysis, Review, Triage and StatusReporter are read-only and check the model's output against evidence before drafting. Reads the repository's agent instruction files (`AGENTS.md`, `CLAUDE.md`, Copilot and Cursor rules). |
| `ronin-scheduler` | The durable queue: per-repo lanes, compare-and-set claims, retry and backoff, block on escalation or budget, crash recovery, the lifecycle walk, status cards and lessons. PR sync and `Triggers` (labels and `/ronin` comments → runs: who may ask, once per event via the audit log, hourly limit, cost cap) run beside the queue in `serve`. |
| `ronin-api` | HTTP API and the embedded dashboard. |
| `ronin-tui` | Terminal UI. |
| `ronin-cli` | `ronin`: config (`./config.toml`, else the per-user config), secrets (env/.env/keyring, the providers' own variables, the GitHub CLI sign-in), `ronin setup` (detection, one-screen proposal), `ronin status` / `enable` / `disable` (in-place config edits that keep comments), wiring, commands, OpenTelemetry export (feature `otel`, on by default). |

## A run, end to end

1. **Task in.** `ronin tasks pull` (or `resolve_task` on demand) fetches issues from the tracker
   into the unified `Task` (status mapped, description in Markdown, acceptance criteria,
   repository resolved), and upserts them so a task keeps its id across pulls.
2. **Queue.** `Scheduler::enqueue` stores a `Run` in `queued` with its budget, mode, `ask`,
   `reply_to`, `dry_run`, and its **lane**: the repository key, or `<repo>#read` for read-only
   modes. Writers never share a checkout; readers never wait behind writers.
3. **Claim.** A scheduling pass takes the oldest queued run of each free lane, up to
   `max_concurrent_lanes`, and claims it with an atomic `queued → preparing` compare-and-set in
   the store. Two schedulers (or a scheduler and `ronin run --wait`) never start the same run.
4. **Execute.** The mode runs inside a `RunContext`. Its work is a sequence of **idempotent
   steps** keyed by name and input. A step's result is journaled; on resume a finished step
   replays from the journal for free. Every provider call goes through the context, which
   checks the mode's capabilities, enforces the budget *before* paid calls, wraps the call in
   a circuit breaker, redacts what goes out and what comes back, and audits it.
5. **Outcome.** The runner walks the state machine
   (`preparing → planning → executing → verifying → packaging → reporting → completed`) and maps
   errors to outcomes. An escalation or an exhausted budget becomes `blocked`, with a card
   saying what is needed. A transient provider error or an open circuit is requeued with backoff,
   up to `max_attempts`. Anything else is `failed`.
6. **Report.** The status card (Ask / Done / Proof / Risks / Next) and the `RONIN_DONE`
   terminator are stored on the run and as an artifact. If `reply_to` is set, the card is
   drafted to that channel, and the **send gate** decides whether it waits for a human.
7. **Remember.** Lessons go to memory so the next run, and StatusReporter, can cite them.
8. **Human.** Approve or reject drafts, review the draft PR, `ronin pr mark-ready`, merge.

### Development mode

```
preflight (ticket specific enough?) → baseline checks (failing → report, don't fix)
→ recall memory → recon (which files to read) → plan (≤ 7 steps, files, risks)
→ sensitive-change gate → for each step: edit → check → bounded fix loop
→ full verification (check, test, lint) → diff → [dry run stops here]
→ conventional commit (Refs/Ronin-Run trailers) → push (no force) → draft PR → remember → card
```

The model never touches the filesystem directly. It proposes edits as JSON. The mode applies
them only to files it has already shown the model in full, and only through
`RunContext::write_file`, which checks the capability, confines the path to the worktree and
audits the write. A repo without a PR host (`local_git`) ends at the pushed
branch.

With an agent engine (`claude_code`, `codex`, `gemini`, `copilot`, `aider`) the recon → plan → edit steps
are the agent's:

```
baseline → recall memory → instruction files
→ [BugFix: agent adds tests only → tests must fail on an assertion, else feedback / stop]
→ agent run (RunContext::run_agent: budget-capped, redacted, audited, breaker)
→ review_changes on the real diff (out of contract → feedback; sensitive → escalate)
→ full verification by Ronin (failing → feedback to the agent, bounded)
→ the same diff → commit → push → draft PR → remember → card
```

Each agent invocation is an idempotent step, so a resumed run does not pay for it twice, and
its final message, report and refused tool calls are kept as a run artifact.

### StatusReporter mode

It gathers live state (tracker, PRs and checks, memory), numbers every fact as evidence `[E1]…`,
and asks the model for an answer that cites them. Uncited claims are dropped and counted in the
risks. Evidence that disagrees with the stored snapshot is reconciled in favour of the live
source.

## Persistence

| Concern | Local (default) | Team |
|---------|-----------------|------|
| Tasks, runs, steps, checkpoints, artifacts, drafts, audit | `FileStore`: one JSON snapshot, lock file plus atomic replace, reloads when another process writes | `MongoNoSql` |
| Memory (vectors + BM25) | `FileIndex`: records with embeddings in JSON, indexes rebuilt in process | `QdrantMemory` (dense + sparse BM25 vectors) |

Both local backends pass the same conformance suite as the in-memory and Mongo/Qdrant ones
(`crates/ronin-memory/tests/conformance.rs`).

### Timelines

`ronin_core::timeline` assembles a task's timeline on read; nothing extra is stored. It joins
the run's state changes, its steps (start, finish, attempts), its artifacts and the run's audit
entries (commands carry exit code and duration, so their events start when the command did),
assigns each event a phase, and derives per-phase spans, the PR as last seen and the task's
outcome. `ronin_scheduler::sync_pull_requests`, run by `serve` every `scheduler.pr_sync_secs`,
asks the code host about each PR a run opened that is not merged or closed and appends a
`pr_updated` audit entry when its state, checks or review changed. The CLI, the API
(`/api/history`, `/api/tasks/{key}/timeline`, `/api/tasks/{key}/artifacts/{id}`) and the
dashboard all read the same functions.

## Processes

* `ronin serve`: the scheduler loop. At startup it resumes runs a crash left active. On Ctrl-C it
  cancels running work, which goes back to the queue and replays its finished steps later.
  Beside the queue it follows the PRs Ronin opened (`pr_sync_secs`), read-only, and polls
  `[triggers]` sources (`poll_secs`) for labels and `/ronin` comments that queue runs.
* `ronin triggers poll [--run]`: one trigger poll, optionally running what it queued in-process
  (from cron, with no `serve`).
* `ronin serve --api`: adds the HTTP API and dashboard on `127.0.0.1:7878`.
* `ronin run KEY --mode M --wait`: runs one run in-process, with no `serve` needed.
* `ronin tui`: reads the same store; decisions go through the same `Services`.
* `ronin mcp`: an MCP server on stdio, started by the developer's assistant. Runs it starts
  execute in-process; when the client disconnects they stop at their next step and go back to
  the queue for `ronin serve`.

They coordinate only through the store, so any mix of them on one machine is safe.

## Extending

* **A coding agent:** implement `CodingAgent` (`run`, `health`, `reads_on_its_own`) in
  `ronin-agents`, register it with `Services::with_agent` in `app.rs`, and select it with
  `[modes.development] engine`. Ronin's checks around it apply unchanged.
* **A tracker / SCM / LLM / channel:** implement the trait in `ronin-core::traits`, register it in
  `ronin-cli/src/app.rs`, and add wiremock tests in the provider crate. The context, gate, budget
  and audit apply automatically.
* **A mode:** implement `AgentMode` (preflight, execute → `ModeOutcome`), declare its
  capabilities in `ModeKind::capabilities`, and add it to the resolver in `app.rs` and
  `ronin_modes::mode_for`.

## Status

| Area | Built | Not yet |
|------|-------|---------|
| Modes | Development, BugFix, Tester, Docs, Analysis, Review, Triage, StatusReporter | |
| Trackers | Jira (Cloud, Data Center), Azure DevOps, GitHub Issues, Linear (all read-only by design) | |
| SCM | LocalGit, GitHub | GitLab, Azure Repos |
| LLM | OpenAI and OpenAI-compatible (Ollama `/v1`, vLLM, LM Studio via `base_url`), Anthropic (Claude), a model per mode | Native Ollama, Bedrock / Vertex |
| Coding agents | Claude Code, Codex CLI, Gemini CLI, GitHub Copilot CLI, Aider (headless, as the engine for the change modes) | GitHub's cloud Copilot coding agent |
| Channels | Slack, GitHub PR/issue comment, Jira comment | Teams, Email, Azure DevOps and Linear comments |
| Distribution | `install.sh`, `install.ps1` (checksum-verified, then start setup), release workflow for 5 targets (draft releases), per-user config | Code signing, build attestations, Homebrew/winget/Scoop/apt packages |
| Onboarding | `ronin setup`: detects the repository (GitHub, Azure Repos), ticket keys, CLI sign-ins (`gh`, `az`), API keys, coding agents, a local Ollama and who you are; one screen, Enter accepts; `--yes`; reuses `gh` and `az` sign-ins (Azure tokens refreshed); optional CLI installs and browser sign-ins; adds Ronin to Claude Code; `ronin status` (what is used, where keys come from) and `ronin enable` / `disable` for optional parts | Browser sign-in without a CLI (OAuth apps), Jira and Linear sign-in without a token |
| Triggers | GitHub: labels and `/ronin` comments, polled | Webhooks; GitLab (needs a GitLab tracker and SCM) |
| Assistants (MCP) | `ronin mcp`: stdio, tools for tickets, runs, timelines, artifacts, drafts (read-only), memory | MCP resources and prompts; the 2026-07-28 stateless protocol |
| Memory | Local, Qdrant, MongoDB | |
| Surfaces | CLI, API, dashboard (with task history and timelines), TUI | Timeline view in the TUI |
| Follow-up | Task timelines and history, named test stages with counts, PR state after the draft (ready, checks, review, merged, closed) | Posting the timeline to the ticket, notifications, a team metrics view |
| Observability | `tracing` logs (`-v`, `RUST_LOG`), audit log, OpenTelemetry traces (OTLP/HTTP) | OTel metrics |
