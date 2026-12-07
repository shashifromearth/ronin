# Ronin safety model

Ronin writes code, opens pull requests and drafts messages for people. The design rule is
simple: **everything Ronin produces is a draft until a human promotes it.** Ronin never merges,
never marks a pull request ready, and never sends a message on its own under the default
policy. This document lists every guard, where it is enforced, and the limits you should know.

## The guarantees

| # | Guarantee | Enforced in |
|---|-----------|-------------|
| 1 | Outbound messages (Slack, Teams, email, comments) are held as drafts. Under `draft_only` nothing is sent until a human approves it. | `SendGate` (`ronin-core/src/policy.rs`), `RunContext::draft`, `Services::send_draft` |
| 2 | An approval covers the exact text approved. Any edit after approval voids it, and the send is refused. | `Draft::approve` fingerprint, checked again in `SendGate::release` |
| 3 | `SendGate::release` is the only way to get an `ApprovedDraft`, and a channel can only send an `ApprovedDraft`. | type-level: `CommChannel::send(&ApprovedDraft)` |
| 4 | A failed send drops the approval. Retrying needs a fresh human yes. | `Services::send_draft` |
| 5 | Pull requests are always opened as **drafts**. Marking ready needs a human `Approval` and an explicit `ronin pr mark-ready`. Following a PR afterwards (`pr_sync_secs`, `ronin pr sync`) only reads its state from the host. | `GitHubScm::open_pull_request` (`draft: true`), `GitHubScm::mark_ready` refuses non-human approvals, `sync_pull_requests` calls only `get_pull_request` (`ronin-scheduler/src/pr_sync.rs`) |
| 6 | Ronin never force-pushes, and only pushes branches under its prefix (`ronin/`). Worktrees are created without upstream tracking. | `LocalGit::push`, `LocalGit::check_branch` (`ronin-scm/src/local.rs`) |
| 7 | Each mode may only do what its contract allows (System.md). Analysis, Review, Triage and StatusReporter cannot write files or push. Tester may change only test files and Docs only documentation, checked on every write and again on the full diff before commit (a dependency lockfile that a build command regenerated is left uncommitted and audited; any other out-of-contract change stops the run). No mode can send. Trackers are read-only: Triage proposes, it never assigns, relabels or closes. | `RunContext::require`, `missing_write_capability` (`ronin-core/src/context.rs`), per-mode capability sets (`ronin-core/src/mode.rs`), the read-only `IssueTracker` trait |
| 8 | Changes that touch auth, payments, migrations, CI secrets or public API specs, or that span more than 3 modules, **stop the run** and ask a human. | `ChangeRisk::assess` (`ronin-core/src/safety.rs`) → `Escalation` |
| 9 | Repo commands run directly, never through a shell. Shells, interpreters of arbitrary strings, network, privilege and git tools are refused. The environment is scrubbed to a passthrough list, so tokens in Ronin's environment never reach repo scripts. | `check_command`, `DENIED_PROGRAMS`, `PASSTHROUGH_ENV` (`ronin-core/src/workspace.rs`) |
| 10 | File access is confined to the task's worktree. `..`, absolute paths and symlink escapes are refused. | `RelPath`, `LocalWorkspace` |
| 11 | Secrets come from `RONIN_*` variables, a `.env` file, the OS keyring, or the providers' own variables (`ANTHROPIC_API_KEY`, `OPENAI_API_KEY`, `GEMINI_API_KEY`, `COPILOT_GITHUB_TOKEN`), never from `config.toml`. Two sign-ins can be reused instead, and neither is ever written down: the GitHub CLI's token (only with `[ronin] github_cli_login = true`, asked from `gh` at start) and Azure CLI tokens (only with `auth = "azure_cli"`, kept in memory and refreshed before they expire). Every loaded secret is registered with the redactor, which also matches common token shapes, JWTs included. | `ronin-cli/src/secrets.rs`, `ronin-cli/src/logins.rs`, `ronin-trackers/src/azure_devops/azure_cli.rs`, `Redactor` (`ronin-core/src/secret.rs`) |
| 12 | Redaction runs on prompts before they reach the LLM, on command output, drafts, PR text, artifacts, memory records and errors that leave the API. | `RunContext::llm`, `RunContext::redact`, `ApiState::err` |
| 13 | `git` gets tokens through host-scoped `http.<url>.extraHeader` in `GIT_CONFIG_*` env, never in URLs or argv. `protocol.ext.allow=never`. Errors are redacted. | `GitRunner` (`ronin-scm/src/git.rs`) |
| 14 | Every run has a budget: tokens, dollars, LLM calls, steps, wall clock. A call that would cross a limit is refused **before** it is made, and the run blocks. | `BudgetTracker::check_before_llm` (`ronin-core/src/budget.rs`) |
| 15 | Each provider sits behind a circuit breaker. Repeated failures open it, and runs requeue with backoff instead of hammering a broken API. | `CircuitBreaker` (`ronin-core/src/circuit.rs`), scheduler retry |
| 16 | The audit log is append-only and hash-chained (SHA-256, each entry seals the previous hash). Tampering shows up in `ronin audit verify`. | `AuditEntry::seal`, `verify_chain` (`ronin-core/src/audit.rs`) |
| 17 | `--dry-run` plans, edits and verifies in a scratch worktree of its own (`<task>-dry-run`), and drafts, but never commits, pushes, opens PRs or sends, under any policy. | `RunContext::refuse_in_dry_run` on commit, push and PR; the send gate on drafts; DevelopmentMode stops after verification |
| 18 | BugFix proves the bug before changing code: only test edits are allowed until a test fails for the right reason (not a build error). No reproduction means the run stops and asks. | `DevelopmentMode::reproduce` (`ronin-modes/src/development/mod.rs`) |
| 19 | Review and Triage output is validated before it is drafted: review comments must point at files and lines in the diff, triage duplicates must be real candidates and owners must be configured routes. | `review::validate`, `triage::validate` (`ronin-modes`) |
| 20 | OpenTelemetry export is off unless an endpoint is set. Spans carry ids, names, token counts and costs, never prompts, diffs or message bodies. | `ronin-cli/src/telemetry.rs`, spans in `RunContext` |
| 21 | An external coding agent (`engine = "claude_code"`) gets no Ronin credentials (scrubbed environment; an API key only when `auth = "api_key"`), only file tools, read-only git and the project's verification commands (`--permission-mode dontAsk` refuses anything else), no web or MCP tools, not the user's own Claude Code settings, and turn, cost (capped by the run budget) and time limits. Ronin then checks the real diff: out-of-contract files go back to the agent, a sensitive-area change escalates, its own verification must pass, and the commit enforces guarantees 7 and 8 again. BugFix keeps its reproduction gate (test files only, must fail). | `ClaudeCodeAgent` (`ronin-agents/src/claude_code.rs`), `RunContext::run_agent`, `RunContext::review_changes`, `DevelopmentMode::delegate` |
| 22 | The other coding agents get the same environment scrubbing, private run files outside the worktree and checks afterwards. `engine = "codex"` runs in Codex's `workspace-write` sandbox with network access off, approvals off, web search off, and the user's own Codex config and rules ignored; `-c` overrides that would loosen that are refused. `engine = "gemini"` runs under a per-run admin policy that denies every tool except file tools, read-only git and whole verification commands (no shell syntax), with YOLO mode disabled, no extensions or MCP servers, and the repository's own settings untrusted unless `trust_workspace = true`. `engine = "copilot"` runs `copilot -p` with only the file tools and the shell available (no web fetch, subagents, skills or questions), `--allow-tool` for file writes, read-only git and whole verification commands only (anything else is refused in `-p` mode), `git push`, `git commit` and `gh` denied outright, no URL allowed, the built-in MCP servers off, the worktree untrusted (so the repository's MCP servers, hooks and extensions stay off) and no auto-update; arguments or variables that would loosen that (`--allow-all*`, `--yolo`, `--allow-tool`, `--allow-url`, `--add-dir`, `--trust-folder`, `COPILOT_ALLOW_ALL`, `GH_TOKEN`…) are refused, a token reaches it only with `auth = "api_key"`, and that token may not be classic or the same as `github_token`. `engine = "aider"` runs with auto-commits, shell commands, linting, testing, URL fetching, analytics and update checks off and Ronin's own empty config; it refuses a worktree carrying `.env` or `.aider.*` settings (which could send the key to another endpoint) unless `trust_repo_config = true`. | `CodexAgent`, `GeminiAgent`, `CopilotAgent`, `AiderAgent` (`ronin-agents/src/`), `ronin-agents/tests/cli_agents.rs` |
| 23 | The MCP server (`ronin mcp`) has no tool to approve, reject or send a draft, approve a sensitive change, mark a PR ready or merge: an assistant can read drafts and start runs, and every human gate above stays human. It opens no port (stdio, as a child of the developer's own client). `--read-only` offers only tools that change nothing. A run it starts is capped by `[budget]`, then `[mcp] max_cost_usd`, then the call's own cap, each only lowering it, and its audit entry names the requesting client. Every result passes through the redactor, and ticket text, memory, drafts and artifacts are labelled as data, not instructions. | `ronin-mcp/src/lib.rs`, `ronin-mcp/src/tools.rs`, `ronin-mcp/tests/mcp.rs` |
| 24 | A GitHub label or `/ronin` comment queues a run only when its author is in `[triggers] allowed_users` (default: the token's own owner), or GitHub vouches for their access and `allow_collaborators` is on. Strangers are refused and the refusal is recorded. Each comment or label event is acted on at most once (recorded by id in the audit log, across restarts); editing an old comment never triggers. Triggered runs are limited per rolling hour, capped by `[triggers] max_cost_usd` below `[budget]`, and one per issue and mode at a time. Polling only reads from GitHub. A triggered run is an ordinary run: draft PR or held draft comments, sensitive areas still blocked for a human. | `ronin-scheduler/src/triggers.rs`, `ronin-trackers/src/github/trigger.rs`, `ronin-scheduler/tests/triggers.rs` |
| 25 | The HTTP API binds to `127.0.0.1`. Changes need a bearer token, and without one the API is read-only. Binding elsewhere is refused without a token. Foreign `Host` headers are rejected (DNS rebinding). The dashboard renders data as text only, under a strict CSP. | `ronin-api/src/lib.rs` |

## Send policies

| Policy | Behaviour | When |
|--------|-----------|------|
| `draft_only` (default) | Every message waits for a human approval. | Always, unless you have a reason. |
| `allow_list` | Auto-send only to listed targets (`slack:#ronin-status`, `slack:#ronin-*`). Everything else waits. | A dedicated status channel. |
| `autonomous` | Sends everything. Logged loudly, and flagged by `ronin config check`. | Sandboxes only. |

`--send-policy` overrides the config for one invocation. Dry runs never send.

## Human checkpoints

* **Approve a draft:** `ronin drafts approve <id> [--send]`, the TUI (`a`, then `s`), or the dashboard.
  Your name goes into the audit log (`--as`, `[ronin] actor`, or the OS user).
* **Sensitive change:** the run blocks with a card that explains why. Re-run it with
  `ronin run KEY --mode development --wait --allow-sensitive` once you accept the risk. The
  override is recorded as a `sensitive_override` audit entry under your name.
* **Promote a PR:** `ronin pr mark-ready <url>`. Ronin never does this itself.
* **Merge:** always a human, in your SCM.

## Known limits (read these)

* **Sensitive-area detection is path-based.** It is deliberately over-eager (`session`, `permission`,
  `billing`… anywhere in a path), but a sensitive change in an innocently named file will not be
  caught. The draft PR and its human review are the backstop.
* **Verification is only as good as the repo's tests.** Ronin runs the project's check, test and
  lint commands, and reports a failing baseline instead of "fixing" it. Untested behaviour is still
  untested.
* **The local backend is for one machine.** `FileStore` and `FileIndex` are safe across processes
  on the same host (lock file plus atomic replace), but not on network filesystems. Use MongoDB
  and Qdrant (`docker-compose.yml`) for a team.
* **One API token is one identity.** Whoever holds `RONIN_API_TOKEN` can approve under any name
  they type. The name is recorded, but not verified. Put the API behind your SSO proxy if several
  people use it.
* **`--allow-sensitive` applies only to the run executed by that same command** (it requires
  `--wait`). Approvals are not persisted for another process to pick up.
* **`ronin serve` resumes interrupted runs at startup.** A run that another process on the same
  computer is still executing (`ronin run --wait`, a second `serve`) holds a lock file in
  `<data_dir>/locks` and is left alone; the OS drops the lock if that process dies, so crashed runs
  still resume. Processes on *different* computers sharing one Mongo store cannot see each other's
  locks: run one `serve` per store.
* **Prompt injection.** Ticket text, code and memory reach the model. Ronin limits the blast radius
  (capabilities, worktree confinement, command denylist, scrubbed env, draft-only outputs,
  budgets) rather than trying to detect injection.
* **A coding agent acts first and is checked after.** Ronin checks the built-in engine's edits one
  by one, before they are written. An external agent edits the worktree itself, so out-of-contract
  and sensitive changes are caught on its diff afterwards (and nothing leaves the worktree before
  that), not prevented as they happen. Its shell commands are confined by Claude Code's own
  sandbox only where that exists (macOS, Linux, WSL2; `sandbox = "auto"`): on native Windows they
  run with your user's rights, limited to the allowed commands. The repository's own
  `.claude/settings.json` and `CLAUDE.md` are loaded (`bare = true` skips them) and are as trusted
  as the repository's build scripts.
* **Codex, Gemini CLI, Copilot CLI and Aider are confined by their own controls.** Codex's
  sandbox depends on the platform (Seatbelt, Landlock, or Windows' restricted token). Gemini
  CLI's policy limits which tools and commands run, not what an allowed command does; set
  `sandbox` for OS-level isolation. Copilot CLI's permission rules work the same way: they
  decide which commands run (GitHub does not document how chained commands are matched, so Ronin
  refuses shell syntax in `allowed_commands` and relies on the CLI's own parsing), and it may
  read and write the system temp folder as well as the worktree, where Ronin keeps the task
  file. Its JSON output format is undocumented, so tokens and refusals are read where it reports
  them. Aider runs no commands, but can edit any file in the worktree. Their flags follow each CLI's
  documentation at the time of writing and were checked against fakes, not the real CLIs: run
  `ronin config check` and one dry task after upgrading a CLI.
* **An assistant connected over MCP can start runs.** Each one costs money (within the caps) and
  pushes a `ronin/` branch with a draft PR, like `ronin run`. Clients usually ask before a tool
  call, but many let you auto-approve tools: keep `start_run` behind a prompt, or use
  `--read-only`. Text that reaches the assistant through Ronin (tickets, memory, run output) can
  carry prompt injection; it is labelled as data, which helps but does not stop a model from
  following it.
* **Triggers trust GitHub's word on who wrote a comment.** Anyone who can act as an allowed login
  on GitHub (a leaked GitHub session or token) can start runs, within the hourly limit and cost cap.
  `allow_collaborators = true` widens this to everyone GitHub marks owner, member or collaborator,
  and org members need not have write access. The comment's text becomes the run's instructions.
* **A reused sign-in carries that CLI's access.** With `github_cli_login`, Ronin acts with your
  GitHub CLI login, whose scopes (`repo`, `read:org`, `gist`) are wider than a fine-grained token
  limited to one repository. With `auth = "azure_cli"`, it acts as your Entra identity in Azure
  DevOps. The tracker reads only, and pull requests are drafts either way, but use a narrow token
  when that matters.
* **Setup changes the machine only where you tick it.** Installing the GitHub or Azure CLI (with
  winget or Homebrew) starts unticked; a coding agent is installed only when you pick "Install …"
  on the "Writes code" line (winget or Homebrew for Claude Code, npm for the Codex, Gemini
  and Copilot CLIs); browser sign-ins run the CLI's own `login` command; adding
  Ronin to Claude Code runs `claude mcp add --scope user`. Detection only reads: git, `PATH`,
  `gh auth token`, `az account show`, and a local Ollama on 127.0.0.1. Your name, email and
  computer name are shown on the screen and used for defaults; nothing is sent anywhere.
* **The install scripts trust the release they download from.** They check each archive against
  the release's `SHA256SUMS`, which catches a corrupted or swapped download but not a compromised
  release, since both files come from the same place. The binaries are not code-signed. `ronin setup`
  always writes `send.mode = "draft_only"` and keeps secrets out of the config file.
* **Review comments are drafts, not a gate.** A clean Ronin review does not mean the change is
  correct; it reads only the diff and the files it fetched.
* **Audit verification detects tampering, it does not prevent it.** Someone with write access to
  the state file can rewrite the whole chain consistently. Ship `ronin audit tail --json` to
  write-once storage if you need non-repudiation.

## Reporting

Treat a way to make Ronin send, push, merge or promote without a human as a security bug. Report it privately as described in [SECURITY.md](SECURITY.md).
