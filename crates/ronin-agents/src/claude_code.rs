//! `ClaudeCodeAgent`: the Claude Code CLI as a coding engine.
//!
//! One invocation is `claude -p` in the worktree, with the task on stdin and a JSON result on
//! stdout. What Ronin pins down on every run:
//!
//! * **Permissions:** `--permission-mode dontAsk`, so anything not explicitly allowed is refused
//!   instead of waiting for a human. Allowed: reading and editing files, plus the project's own
//!   verification commands and read-only `git status/diff/log` as `Bash(...)` rules. Web tools
//!   are removed. Committing and pushing stay Ronin's job.
//! * **Isolation:** the user's own Claude Code settings are not loaded (only the project's, so a
//!   repository's conventions still apply), no MCP servers, no session saved. Optionally the
//!   built-in sandbox (`sandbox`, macOS/Linux/WSL2) confines its shell commands.
//! * **Environment:** cleared down to toolchain variables; Ronin's credentials never reach it.
//!   Auth is the user's Claude login, or an API key Ronin passes explicitly.
//! * **Caps:** `--max-turns`, `--max-budget-usd` (lowered to what the run budget has left) and a
//!   wall-clock timeout that kills the process.
//!
//! The CLI's own JSON result gives the end state, cost, turns, refused tool calls and the final
//! report (`--json-schema`), which Ronin uses for the commit message and the PR.

use std::path::{Path, PathBuf};

use async_trait::async_trait;
use ronin_core::budget::Usd;
use ronin_core::secret::{Redactor, Secret};
use ronin_core::traits::agent::{AgentOutcome, AgentTask, CodingAgent};
use ronin_core::traits::llm::TokenUsage;
use ronin_core::traits::scm::Worktree;
use ronin_core::traits::workspace::CommandSpec;
use ronin_core::workspace::tail;
use ronin_core::{Result, RoninError};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::process::Command;

use crate::common::{self, command_line};

/// Tools the agent may always use: reading, searching and editing files in the worktree.
pub const FILE_TOOLS: &[&str] = &["Read", "Edit", "Write", "Glob", "Grep", "TodoWrite"];
/// Removed entirely: the task is the worktree, not the web.
pub const DENIED_TOOLS: &[&str] = &["WebFetch", "WebSearch"];
/// Read-only git, so the agent can see what it changed.
const GIT_READ: &[&str] = &["git status", "git diff", "git log"];
/// Variables the CLI needs beyond the toolchain set: where its config and login live.
const AGENT_ENV: &[&str] = &["CLAUDE_CONFIG_DIR", "XDG_CONFIG_HOME", "SHELL"];

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ClaudeAuth {
    /// The developer's own Claude login (subscription) on this machine.
    #[default]
    Login,
    /// The `anthropic_api_key` secret, passed as `ANTHROPIC_API_KEY`.
    ApiKey,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SandboxMode {
    /// On where Claude Code supports it (macOS, Linux, WSL2), off on native Windows.
    #[default]
    Auto,
    /// Always on; a run fails where the sandbox is unavailable.
    On,
    Off,
}

impl SandboxMode {
    pub fn enabled(self) -> bool {
        match self {
            SandboxMode::Auto => !cfg!(windows),
            SandboxMode::On => true,
            SandboxMode::Off => false,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ClaudeCodeConfig {
    /// The CLI: `claude`, or a full path.
    pub command: String,
    /// Arguments placed before Ronin's own (a wrapper script, `npx` package name…).
    pub args: Vec<String>,
    /// `opus`, `sonnet`, a full model name… Unset: the CLI's default.
    pub model: Option<String>,
    /// Tried in order when the model is overloaded, e.g. `sonnet`.
    pub fallback_model: Option<String>,
    pub max_turns: u32,
    /// Per invocation; lowered to what the run budget has left.
    pub max_cost_usd: f64,
    pub timeout_secs: u64,
    pub auth: ClaudeAuth,
    pub sandbox: SandboxMode,
    /// `--bare`: skip CLAUDE.md, hooks, skills and plugins entirely. Needs `auth = "api_key"`.
    pub bare: bool,
    /// Extra environment variable names passed through (Bedrock/Vertex settings, a proxy…).
    pub pass_env: Vec<String>,
    /// Extra permission rules, e.g. `Bash(npm run build *)`.
    pub allowed_tools: Vec<String>,
}

impl Default for ClaudeCodeConfig {
    fn default() -> Self {
        Self {
            command: "claude".into(),
            args: Vec::new(),
            model: None,
            fallback_model: None,
            max_turns: 60,
            max_cost_usd: 5.0,
            timeout_secs: 1_800,
            auth: ClaudeAuth::Login,
            sandbox: SandboxMode::Auto,
            bare: false,
            pass_env: Vec::new(),
            allowed_tools: Vec::new(),
        }
    }
}

pub struct ClaudeCodeAgent {
    config: ClaudeCodeConfig,
    api_key: Option<Secret>,
    redactor: Redactor,
}

impl ClaudeCodeAgent {
    pub fn new(config: ClaudeCodeConfig, api_key: Option<Secret>) -> Result<Self> {
        if config.command.trim().is_empty() {
            return Err(RoninError::Config("claude_code: set `command`".into()));
        }
        if config.max_turns == 0 || config.timeout_secs == 0 {
            return Err(RoninError::Config(
                "claude_code: max_turns and timeout_secs must be positive".into(),
            ));
        }
        let api_key = api_key.filter(|k| !k.is_empty());
        if config.auth == ClaudeAuth::ApiKey && api_key.is_none() {
            return Err(RoninError::Config(
                "claude_code: auth = \"api_key\" needs the anthropic_api_key secret".into(),
            ));
        }
        if config.bare && config.auth != ClaudeAuth::ApiKey {
            return Err(RoninError::Config(
                "claude_code: bare mode does not read your Claude login; use auth = \"api_key\"".into(),
            ));
        }
        let mut redactor = Redactor::new();
        if let Some(key) = &api_key {
            redactor.add_secret(key);
        }
        Ok(Self {
            config,
            api_key,
            redactor,
        })
    }

    /// The permission rules for one task: file tools, read-only git, the task's commands.
    pub fn allowed_tools(&self, commands: &[CommandSpec]) -> Vec<String> {
        let mut rules: Vec<String> = FILE_TOOLS.iter().map(|t| (*t).to_string()).collect();
        let mut shell: Vec<String> = GIT_READ.iter().map(|g| (*g).to_string()).collect();
        shell.extend(commands.iter().map(command_line));
        for command in shell {
            rules.push(format!("Bash({command})"));
            rules.push(format!("Bash({command} *)"));
        }
        rules.extend(self.config.allowed_tools.iter().cloned());
        rules.dedup();
        rules
    }

    /// The command line after the program: everything but the task text, which goes on stdin.
    pub fn arguments(&self, task: &AgentTask, files: &RunFiles) -> Vec<String> {
        let mut args = self.config.args.clone();
        args.extend([
            "-p".into(),
            "Carry out the task given on standard input in this repository. Finish with the final report.".to_string(),
            "--output-format".into(),
            "json".into(),
            "--permission-mode".into(),
            "dontAsk".into(),
            "--max-turns".into(),
            match task.max_turns {
                0 => self.config.max_turns,
                n => n.min(self.config.max_turns),
            }
            .to_string(),
            "--max-budget-usd".into(),
            // Two decimals, never zero: a sliver of budget left must not read as "0.00".
            format!("{:.2}", self.cost_cap(task).dollars().max(0.01)),
            "--strict-mcp-config".into(),
            "--mcp-config".into(),
            files.mcp.display().to_string(),
            "--no-session-persistence".into(),
            "--append-system-prompt-file".into(),
            files.rules.display().to_string(),
        ]);
        if self.config.bare {
            args.push("--bare".into());
        } else {
            // The project's settings and CLAUDE.md, never the user's personal allow rules.
            args.extend(["--setting-sources".into(), "project,local".into()]);
        }
        if let Some(settings) = &files.settings {
            args.extend(["--settings".into(), settings.display().to_string()]);
        }
        if !task.report_schema.is_null() {
            args.extend(["--json-schema".into(), task.report_schema.to_string()]);
        }
        if let Some(model) = task.model.as_ref().or(self.config.model.as_ref()) {
            args.extend(["--model".into(), model.clone()]);
        }
        if let Some(fallback) = &self.config.fallback_model {
            args.extend(["--fallback-model".into(), fallback.clone()]);
        }
        args.push("--allowedTools".into());
        args.extend(self.allowed_tools(&task.allowed_commands));
        args.push("--disallowedTools".into());
        args.extend(DENIED_TOOLS.iter().map(|t| (*t).to_string()));
        args
    }

    fn cost_cap(&self, task: &AgentTask) -> Usd {
        common::cost_cap(self.config.max_cost_usd, task.max_cost)
    }

    fn command(&self, dir: &Path) -> Command {
        let mut command = common::scrubbed(&self.config.command, dir, AGENT_ENV, &self.config.pass_env);
        command
            .env("DISABLE_AUTOUPDATER", "1")
            .env("CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC", "1");
        if let (ClaudeAuth::ApiKey, Some(key)) = (self.config.auth, &self.api_key) {
            command.env("ANTHROPIC_API_KEY", key.expose());
        }
        command
    }
}

/// Files a run passes by path, kept outside the worktree so they never show up in its diff.
pub struct RunFiles {
    dir: PathBuf,
    pub rules: PathBuf,
    pub mcp: PathBuf,
    pub settings: Option<PathBuf>,
}

impl RunFiles {
    async fn create(rules: &str, sandbox: bool) -> Result<Self> {
        let dir = std::env::temp_dir().join(format!("ronin-agent-{}", uuid::Uuid::now_v7()));
        tokio::fs::create_dir_all(&dir).await?;
        let files = Self {
            rules: dir.join("rules.md"),
            mcp: dir.join("mcp.json"),
            settings: sandbox.then(|| dir.join("settings.json")),
            dir,
        };
        tokio::fs::write(&files.rules, rules).await?;
        tokio::fs::write(&files.mcp, json!({ "mcpServers": {} }).to_string()).await?;
        if let Some(path) = &files.settings {
            let settings = json!({
                "sandbox": { "enabled": true, "failIfUnavailable": true, "allowUnsandboxedCommands": false }
            });
            tokio::fs::write(path, settings.to_string()).await?;
        }
        Ok(files)
    }
}

impl Drop for RunFiles {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

/// The CLI's `--output-format json` result.
#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct CliResult {
    #[serde(rename = "type")]
    kind: String,
    subtype: String,
    is_error: bool,
    result: Option<String>,
    structured_output: Option<Value>,
    errors: Vec<String>,
    total_cost_usd: Option<f64>,
    num_turns: u32,
    usage: Option<CliUsage>,
    #[serde(rename = "modelUsage")]
    model_usage: Option<serde_json::Map<String, Value>>,
    permission_denials: Vec<Value>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct CliUsage {
    input_tokens: u64,
    output_tokens: u64,
}

/// The result object: the last line that parses as `{"type": "result", ...}`, else the whole
/// output.
fn parse_result(stdout: &str) -> Option<CliResult> {
    stdout
        .lines()
        .rev()
        .filter(|l| l.trim_start().starts_with('{'))
        .find_map(|l| serde_json::from_str::<CliResult>(l).ok().filter(|r| r.kind == "result"))
        .or_else(|| serde_json::from_str::<CliResult>(stdout.trim()).ok())
}

fn outcome(result: CliResult) -> AgentOutcome {
    // Whole-run tokens from modelUsage when present (it covers subagents); cache reads are left
    // out of the token count, which would otherwise dwarf the run's token budget. Cost is exact.
    let (usage, model) = match &result.model_usage {
        Some(models) if !models.is_empty() => {
            let n = |v: &Value, k: &str| v.get(k).and_then(Value::as_u64).unwrap_or(0);
            let usage = models.values().fold(TokenUsage::default(), |acc, v| TokenUsage {
                prompt_tokens: acc.prompt_tokens + n(v, "inputTokens") + n(v, "cacheCreationInputTokens"),
                completion_tokens: acc.completion_tokens + n(v, "outputTokens"),
            });
            (usage, models.keys().cloned().collect::<Vec<_>>().join(","))
        }
        _ => {
            let u = result.usage.unwrap_or_default();
            (
                TokenUsage {
                    prompt_tokens: u.input_tokens,
                    completion_tokens: u.output_tokens,
                },
                String::new(),
            )
        }
    };
    let denied = result
        .permission_denials
        .iter()
        .map(|d| {
            let tool = d.get("tool_name").and_then(Value::as_str).unwrap_or("tool");
            let input = d.get("tool_input").map(Value::to_string).unwrap_or_default();
            format!("{tool}: {}", tail(&input, 200))
        })
        .collect();
    let message = result
        .result
        .unwrap_or_else(|| result.errors.join("; "))
        .trim()
        .to_string();
    AgentOutcome {
        ok: result.subtype == "success" && !result.is_error,
        end: if result.subtype.is_empty() {
            "unknown".into()
        } else {
            result.subtype
        },
        result: message,
        report: result.structured_output,
        usage,
        cost: Usd::from_dollars(result.total_cost_usd.unwrap_or(0.0).max(0.0)),
        turns: result.num_turns,
        model,
        denied,
    }
}

#[async_trait]
impl CodingAgent for ClaudeCodeAgent {
    fn name(&self) -> &str {
        "claude_code"
    }

    async fn run(&self, worktree: &Worktree, task: &AgentTask) -> Result<AgentOutcome> {
        let files = RunFiles::create(&task.rules, self.config.sandbox.enabled()).await?;
        let mut command = self.command(&worktree.path);
        command.args(self.arguments(task, &files));
        let output = common::run_to_end(
            "claude_code",
            &self.config.command,
            command,
            Some(&task.prompt),
            self.config.timeout_secs,
        )
        .await?;
        let stdout = String::from_utf8_lossy(&output.stdout);
        match parse_result(&stdout) {
            Some(result) => Ok(outcome(result)),
            None => {
                let stderr = String::from_utf8_lossy(&output.stderr);
                let detail = if stderr.trim().is_empty() { stdout } else { stderr };
                Err(RoninError::provider(
                    "claude_code",
                    format!(
                        "exited with {} and no result: {}",
                        output.status,
                        self.redactor.scrub(&tail(detail.trim(), 1_500))
                    ),
                ))
            }
        }
    }

    fn reads_on_its_own(&self) -> Vec<String> {
        // Without `--bare` it loads the project's CLAUDE.md (and CLAUDE.local.md) itself.
        if self.config.bare {
            Vec::new()
        } else {
            vec!["CLAUDE.md".into(), "CLAUDE.local.md".into()]
        }
    }

    async fn health(&self) -> Result<String> {
        let mut command = self.command(&std::env::temp_dir());
        command.args(&self.config.args);
        common::version("claude_code", &self.config.command, command).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn agent(config: ClaudeCodeConfig) -> ClaudeCodeAgent {
        ClaudeCodeAgent::new(config, None).unwrap()
    }

    #[test]
    fn configuration_is_checked() {
        let api = ClaudeCodeConfig {
            auth: ClaudeAuth::ApiKey,
            ..Default::default()
        };
        assert!(
            ClaudeCodeAgent::new(api.clone(), None).is_err(),
            "api_key auth needs the key"
        );
        assert!(ClaudeCodeAgent::new(api, Some(Secret::new("sk-ant-x-123456"))).is_ok());
        let bare = ClaudeCodeConfig {
            bare: true,
            ..Default::default()
        };
        assert!(
            ClaudeCodeAgent::new(bare, None).is_err(),
            "bare mode cannot use the login"
        );
    }

    #[test]
    fn permissions_cover_files_git_reads_and_the_task_commands_only() {
        let agent = agent(ClaudeCodeConfig {
            allowed_tools: vec!["Bash(npm run build *)".into()],
            ..Default::default()
        });
        let rules = agent.allowed_tools(&[CommandSpec::parse("cargo test --quiet").unwrap()]);
        for expected in [
            "Edit",
            "Bash(git diff *)",
            "Bash(cargo test --quiet)",
            "Bash(cargo test --quiet *)",
            "Bash(npm run build *)",
        ] {
            assert!(rules.iter().any(|r| r == expected), "{expected} in {rules:?}");
        }
        assert!(!rules.iter().any(|r| r.contains("git push") || r.contains("git commit")));
    }

    #[test]
    fn the_cost_cap_is_the_lower_of_task_and_config() {
        let agent = agent(ClaudeCodeConfig::default());
        let mut task = AgentTask::default();
        assert_eq!(agent.cost_cap(&task), Usd::from_dollars(5.0));
        task.max_cost = Usd::from_dollars(1.25);
        assert_eq!(agent.cost_cap(&task), Usd::from_dollars(1.25));
        task.max_cost = Usd::from_dollars(50.0);
        assert_eq!(agent.cost_cap(&task), Usd::from_dollars(5.0));
    }

    #[test]
    fn parses_success_and_error_results() {
        let ok = r#"{"type":"result","subtype":"success","is_error":false,"result":"Done.","num_turns":7,
            "total_cost_usd":0.42,"structured_output":{"summary":"s"},
            "modelUsage":{"claude-opus-5-5":{"inputTokens":100,"outputTokens":50,"cacheReadInputTokens":90000,"cacheCreationInputTokens":10}},
            "permission_denials":[{"tool_name":"Bash","tool_use_id":"t1","tool_input":{"command":"git push"}}]}"#
            .replace('\n', " ");
        let out = outcome(parse_result(&format!("noise\n{ok}\n")).unwrap());
        assert!(out.ok);
        assert_eq!((out.turns, out.cost), (7, Usd::from_dollars(0.42)));
        assert_eq!(out.usage.prompt_tokens, 110, "cache reads stay out of the token budget");
        assert_eq!(out.model, "claude-opus-5-5");
        assert_eq!(out.report.unwrap()["summary"], "s");
        assert!(out.denied[0].starts_with("Bash:") && out.denied[0].contains("git push"));

        let err = r#"{"type":"result","subtype":"error_max_turns","is_error":true,"errors":["hit the turn cap"],"num_turns":60}"#;
        let out = outcome(parse_result(err).unwrap());
        assert!(!out.ok);
        assert_eq!(out.end, "error_max_turns");
        assert_eq!(out.result, "hit the turn cap");
        assert!(parse_result("not json at all").is_none());
    }
}
