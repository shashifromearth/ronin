# Models, coding agents and team conventions

Ronin works with OpenAI-compatible models (OpenAI, vLLM, LM Studio, Ollama) and Anthropic Claude, and can hand the code edit itself to the coding agent you already use: Claude Code, OpenAI Codex CLI, Gemini CLI, GitHub Copilot CLI or Aider. Ronin keeps the safety checks, verification, commit and draft PR.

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

---

[Back to the README](../README.md)
