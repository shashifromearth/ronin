# Contributing to Ronin

Thanks for helping. Bug reports, ideas, docs fixes and code are all welcome.

## Ask or report

- **Bug?** Open an issue with the *Bug report* form: what you ran, what you expected, what
  happened, and the output of `ronin --version` and `ronin status`.
- **Idea?** Open an issue with the *Feature request* form. Say what problem it solves.
- **Security problem?** Don't open a public issue. Follow [SECURITY.md](SECURITY.md).

## Build and test

You need [Rust](https://rustup.rs) 1.89 or newer and git. Python 3 is used by some tests.

```sh
git clone https://github.com/shashifromearth/ronin.git
cd ronin
cargo build
cargo test --workspace
```

Before you open a pull request, run the same checks as CI:

```sh
cargo fmt --all -- --check
cargo clippy --workspace --all-targets --locked -- -D warnings
cargo test --workspace --locked
```

The desktop app is a separate workspace:

```sh
cd desktop
cargo clippy --all-targets -- -D warnings
cargo test
```

Try a change end to end without accounts: `cargo run -p ronin-examples --example demo`.

## Pull requests

- Keep each PR small and about one thing.
- Add or update tests for the behaviour you change.
- Update the README or the page in `docs/` that describes it.
- Use a [Conventional Commits](https://www.conventionalcommits.org) title, for example
  `fix: keep a planned run after a restart` or `feat(autopilot): working hours`.
- Never weaken a guarantee in [SAFETY.md](SAFETY.md) (drafts only, human approval, no
  force-push, budgets) without discussing it in an issue first.

## Where things are

| Path | What |
|------|------|
| `crates/ronin-core` | Tasks, runs, budgets, the safety rules and the audit log |
| `crates/ronin-modes` | The eight modes (development, bug fix, review…) |
| `crates/ronin-scheduler` | The queue, Autopilot, Sleep, triggers and PR follow-up |
| `crates/ronin-agents` | Claude Code, Codex, Gemini, Copilot and Aider adapters |
| `crates/ronin-llm` | Anthropic and OpenAI-compatible model clients |
| `crates/ronin-trackers`, `ronin-scm`, `ronin-comm` | Jira, Azure DevOps, Linear, GitHub, Slack |
| `crates/ronin-api`, `ronin-tui`, `ronin-mcp` | HTTP API and dashboard, terminal UI, MCP server |
| `crates/ronin-cli` | The `ronin` binary and `ronin setup` |
| `desktop/` | Ronin Desktop (Tauri 2) |

More in [docs/architecture.md](docs/architecture.md).

## Conduct

Be kind and assume good intent. See [CODE_OF_CONDUCT.md](CODE_OF_CONDUCT.md).

By contributing you agree that your contribution is licensed under the [MIT License](LICENSE).
