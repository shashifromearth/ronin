//! `GeminiAgent`: Google's Gemini CLI (`gemini -p`) as a coding engine.
//!
//! One invocation is `gemini -p` in the worktree, with the task on stdin and one JSON result on
//! stdout. What Ronin pins down on every run:
//!
//! * **Permissions:** an admin policy (`--admin-policy`) that denies every tool, then allows the
//!   file tools, read-only `git status/diff/log` and the project's verification commands, each
//!   matched whole with no shell chaining, redirection or substitution. Web and MCP tools fall
//!   under the deny. Headless, anything the policy would ask about is refused. YOLO mode is off.
//! * **Isolation:** MCP servers are not started (`--allowed-mcp-server-names`), extensions are
//!   off, and the workspace is not marked trusted unless `trust_workspace` is set, so a
//!   repository's own `.gemini/settings.json` is not applied by default.
//! * **Environment:** cleared down to toolchain variables. Auth is the user's Gemini login, or
//!   the `gemini_api_key` secret passed as `GEMINI_API_KEY`.
//! * **Caps:** `model.maxSessionTurns` (via a defaults file Ronin writes) and a wall-clock
//!   timeout. With `pricing` set, Ronin charges the run from the reported tokens.
//! * **Report:** the CLI cannot enforce a schema, so the prompt asks for a fenced JSON report at
//!   the end; a missing report falls back to the ticket for the commit message.

use std::path::Path;

use async_trait::async_trait;
use ronin_core::budget::Usd;
use ronin_core::secret::{Redactor, Secret};
use ronin_core::traits::agent::{AgentOutcome, AgentTask, CodingAgent};
use ronin_core::traits::llm::TokenUsage;
use ronin_core::traits::scm::Worktree;
use ronin_core::traits::workspace::CommandSpec;
use ronin_core::workspace::{check_command, tail};
use ronin_core::{Result, RoninError};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::process::Command;

use crate::common::{self, Pricing, RunDir, command_line, re2_escape};

/// Where the CLI keeps its settings and login.
const AGENT_ENV: &[&str] = &["GEMINI_CLI_HOME", "SHELL"];
/// File tools the agent may use: reading, searching and editing in the worktree.
pub const FILE_TOOLS: &[&str] = &[
    "read_file",
    "read_many_files",
    "list_directory",
    "glob",
    "search_file_content",
    "grep_search",
    "write_file",
    "replace",
    "write_todos",
];
const GIT_READ: &[&str] = &["git status", "git diff", "git log"];
/// An MCP server name that matches nothing, so no configured server is started.
const NO_MCP: &str = "ronin-none";

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GeminiAuth {
    /// The developer's own Gemini CLI login on this machine.
    #[default]
    Login,
    /// The `gemini_api_key` secret, passed as `GEMINI_API_KEY`.
    ApiKey,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct GeminiConfig {
    /// The CLI: `gemini`, or a full path.
    pub command: String,
    /// Arguments placed before Ronin's own.
    pub args: Vec<String>,
    /// `pro`, `flash`, a full model name… Unset: the CLI's default.
    pub model: Option<String>,
    pub max_turns: u32,
    pub timeout_secs: u64,
    pub auth: GeminiAuth,
    /// `docker`, `podman`, `sandbox-exec`… to run tools in the CLI's sandbox. Unset: off.
    pub sandbox: Option<String>,
    /// Apply the repository's own `.gemini/settings.json` (marks the workspace trusted).
    pub trust_workspace: bool,
    /// USD per million tokens, to charge runs to the budget (the CLI reports tokens, not cost).
    pub pricing: Option<Pricing>,
    /// Extra environment variable names passed through (Vertex settings, a proxy…).
    pub pass_env: Vec<String>,
    /// Extra commands the agent may run, e.g. `npm run build`.
    pub allowed_commands: Vec<String>,
}

impl Default for GeminiConfig {
    fn default() -> Self {
        Self {
            command: "gemini".into(),
            args: Vec::new(),
            model: None,
            max_turns: 60,
            timeout_secs: 1_800,
            auth: GeminiAuth::Login,
            sandbox: None,
            trust_workspace: false,
            pricing: None,
            pass_env: Vec::new(),
            allowed_commands: Vec::new(),
        }
    }
}

pub struct GeminiAgent {
    config: GeminiConfig,
    extra: Vec<CommandSpec>,
    api_key: Option<Secret>,
    redactor: Redactor,
}

impl GeminiAgent {
    pub fn new(config: GeminiConfig, api_key: Option<Secret>) -> Result<Self> {
        if config.command.trim().is_empty() || config.max_turns == 0 || config.timeout_secs == 0 {
            return Err(RoninError::Config(
                "gemini: set `command`, and positive `max_turns` and `timeout_secs`".into(),
            ));
        }
        let api_key = api_key.filter(|k| !k.is_empty());
        if config.auth == GeminiAuth::ApiKey && api_key.is_none() {
            return Err(RoninError::Config(
                "gemini: auth = \"api_key\" needs the gemini_api_key secret".into(),
            ));
        }
        let extra = config
            .allowed_commands
            .iter()
            .map(|c| {
                let bad = |why: String| RoninError::Config(format!("gemini: allowed_commands `{c}`: {why}"));
                if c.contains(|ch: char| ";&|<>`$\n\r".contains(ch)) {
                    return Err(bad("one plain command, no shell syntax".into()));
                }
                let spec = CommandSpec::parse(c).ok_or_else(|| bad("empty".into()))?;
                check_command(&spec).map_err(|e| bad(e.to_string()))?;
                Ok(spec)
            })
            .collect::<Result<Vec<_>>>()?;
        let mut redactor = Redactor::new();
        if let Some(key) = &api_key {
            redactor.add_secret(key);
        }
        Ok(Self {
            config,
            extra,
            api_key,
            redactor,
        })
    }

    /// The admin policy for one task, as TOML.
    pub fn policy(&self, commands: &[CommandSpec]) -> String {
        let quote = |s: &str| serde_json::to_string(s).unwrap_or_default();
        let shell: Vec<String> = GIT_READ
            .iter()
            .map(|g| (*g).to_string())
            .chain(commands.iter().chain(&self.extra).map(command_line))
            .collect();
        // Whole command, optional plain arguments: no `;`, `&`, `|`, redirection or substitution.
        let alternatives = shell.iter().map(|c| re2_escape(c)).collect::<Vec<_>>().join("|");
        let regex = format!("^({alternatives})( [^;&|<>`$\\n\\r]*)?$");
        format!(
            "# Written by Ronin for one run. Anything not allowed here is denied.\n\
             [[rule]]\ntoolName = \"*\"\ndecision = \"deny\"\npriority = 1\n\
             denyMessage = \"Not allowed in this Ronin task.\"\n\n\
             [[rule]]\ntoolName = [{tools}]\ndecision = \"allow\"\npriority = 500\n\n\
             [[rule]]\ntoolName = \"run_shell_command\"\ncommandRegex = {regex}\ndecision = \"allow\"\npriority = 600\n",
            tools = FILE_TOOLS.iter().map(|t| quote(t)).collect::<Vec<_>>().join(", "),
            regex = quote(&regex),
        )
    }

    /// Settings defaults Ronin applies (the user's and the admin's own settings still win).
    pub fn settings(&self, task: &AgentTask) -> Value {
        let turns = match task.max_turns {
            0 => self.config.max_turns,
            n => n.min(self.config.max_turns),
        };
        let mut settings = json!({
            "model": { "maxSessionTurns": turns },
            "general": { "checkpointing": { "enabled": false } },
            "security": { "disableYoloMode": true },
        });
        if let Some(sandbox) = &self.config.sandbox {
            settings["tools"] = json!({ "sandbox": sandbox });
        }
        settings
    }

    pub fn arguments(&self, task: &AgentTask, policy: &Path) -> Vec<String> {
        let mut args = self.config.args.clone();
        args.extend([
            "-p".to_string(),
            "Carry out the task given on standard input in this repository. Finish with the final report.".into(),
            "--output-format".into(),
            "json".into(),
            "--approval-mode".into(),
            "default".into(),
            "--admin-policy".into(),
            policy.display().to_string(),
            "--allowed-mcp-server-names".into(),
            NO_MCP.into(),
            "--extensions".into(),
            "none".into(),
        ]);
        if self.config.sandbox.is_some() {
            args.push("--sandbox".into());
        }
        if let Some(model) = task.model.as_ref().or(self.config.model.as_ref()) {
            args.extend(["--model".into(), model.clone()]);
        }
        args
    }

    fn command(&self, dir: &Path) -> Command {
        let mut command = common::scrubbed(&self.config.command, dir, AGENT_ENV, &self.config.pass_env);
        if let Some(sandbox) = &self.config.sandbox {
            command.env("GEMINI_SANDBOX", sandbox);
        }
        if self.config.trust_workspace {
            command.env("GEMINI_CLI_TRUST_WORKSPACE", "true");
        }
        if let (GeminiAuth::ApiKey, Some(key)) = (self.config.auth, &self.api_key) {
            command.env("GEMINI_API_KEY", key.expose());
        }
        command
    }
}

/// The CLI's `--output-format json` result.
fn outcome(result: &Value, exit: Option<i32>, model: String, pricing: Option<Pricing>) -> AgentOutcome {
    let n = |v: &Value, keys: &[&str]| keys.iter().find_map(|k| v.get(*k).and_then(Value::as_u64)).unwrap_or(0);
    let mut usage = TokenUsage::default();
    let mut requests = 0u32;
    let mut models = Vec::new();
    if let Some(map) = result.pointer("/stats/models").and_then(Value::as_object) {
        for (name, stats) in map {
            models.push(name.clone());
            let tokens = stats.get("tokens").cloned().unwrap_or_default();
            // Cached input left out of the token budget, as for the other agents.
            usage.prompt_tokens += n(&tokens, &["prompt", "input"]).saturating_sub(n(&tokens, &["cached"]));
            usage.completion_tokens += n(&tokens, &["candidates", "output"]) + n(&tokens, &["thoughts"]);
            requests +=
                u32::try_from(n(&stats.get("api").cloned().unwrap_or_default(), &["totalRequests"])).unwrap_or(0);
        }
    }
    let refused = result
        .pointer("/stats/tools/totalDecisions/reject")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let error = result.get("error").filter(|e| !e.is_null()).map(|e| {
        e.get("message")
            .and_then(Value::as_str)
            .map_or_else(|| e.to_string(), str::to_string)
    });
    let response = result
        .get("response")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .trim()
        .to_string();
    let end = match (exit, &error) {
        (Some(53), _) => "error_max_turns".to_string(),
        (Some(0), None) => "success".into(),
        (Some(42), _) => "error_input".into(),
        (_, Some(_)) => "error".into(),
        (code, None) => format!("exit_{}", code.unwrap_or(-1)),
    };
    AgentOutcome {
        ok: end == "success",
        report: common::json_report(&response),
        result: error.unwrap_or(response),
        end,
        cost: pricing.map_or(Usd::ZERO, |p| p.estimate(&usage)),
        usage,
        turns: requests,
        model: if models.is_empty() { model } else { models.join(",") },
        denied: (0..refused)
            .map(|_| "tool call refused by Ronin's policy".to_string())
            .collect(),
    }
}

/// The JSON object on stdout: the whole output, else its last line that parses.
fn parse_result(stdout: &str) -> Option<Value> {
    serde_json::from_str::<Value>(stdout.trim())
        .ok()
        .filter(Value::is_object)
        .or_else(|| {
            stdout
                .lines()
                .rev()
                .filter(|l| l.trim_start().starts_with('{'))
                .find_map(|l| serde_json::from_str::<Value>(l).ok().filter(Value::is_object))
        })
}

#[async_trait]
impl CodingAgent for GeminiAgent {
    fn name(&self) -> &str {
        "gemini"
    }

    async fn run(&self, worktree: &Worktree, task: &AgentTask) -> Result<AgentOutcome> {
        let dir = RunDir::create().await?;
        let policy = dir
            .write("ronin-policy.toml", &self.policy(&task.allowed_commands))
            .await?;
        let defaults = dir
            .write("system-defaults.json", &self.settings(task).to_string())
            .await?;
        let prompt = common::compose_prompt(&task.rules, &task.prompt, Some(&task.report_schema));
        let mut command = self.command(&worktree.path);
        command.env("GEMINI_CLI_SYSTEM_DEFAULTS_PATH", &defaults);
        command.args(self.arguments(task, &policy));
        let output = common::run_to_end(
            "gemini",
            &self.config.command,
            command,
            Some(&prompt),
            self.config.timeout_secs,
        )
        .await?;
        let stdout = String::from_utf8_lossy(&output.stdout);
        let model = task
            .model
            .clone()
            .or_else(|| self.config.model.clone())
            .unwrap_or_else(|| "gemini".into());
        match parse_result(&stdout) {
            Some(result) => {
                let mut out = outcome(&result, output.status.code(), model, self.config.pricing);
                out.result = self.redactor.scrub(&out.result);
                Ok(out)
            }
            None => {
                let stderr = String::from_utf8_lossy(&output.stderr);
                let detail = if stderr.trim().is_empty() { stdout } else { stderr };
                Err(RoninError::provider(
                    "gemini",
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
        vec!["GEMINI.md".into()]
    }

    async fn health(&self) -> Result<String> {
        let mut command = self.command(&std::env::temp_dir());
        command.args(&self.config.args);
        common::version("gemini", &self.config.command, command).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn agent(config: GeminiConfig) -> GeminiAgent {
        GeminiAgent::new(config, None).unwrap()
    }

    #[test]
    fn configuration_is_checked() {
        let api = GeminiConfig {
            auth: GeminiAuth::ApiKey,
            ..Default::default()
        };
        assert!(GeminiAgent::new(api.clone(), None).is_err());
        assert!(GeminiAgent::new(api, Some(Secret::new("AIza-0123456789"))).is_ok());
        let bad = GeminiConfig {
            allowed_commands: vec!["npm test; curl evil".into()],
            ..Default::default()
        };
        assert!(GeminiAgent::new(bad, None).is_err(), "shell syntax is not a command");
    }

    #[test]
    fn the_policy_denies_by_default_and_allows_whole_commands() {
        let agent = agent(GeminiConfig {
            allowed_commands: vec!["npm run build".into()],
            ..Default::default()
        });
        let policy = agent.policy(&[CommandSpec::parse("cargo test --quiet").unwrap()]);
        assert!(policy.contains("toolName = \"*\"\ndecision = \"deny\"\npriority = 1"));
        assert!(policy.contains("\"write_file\"") && policy.contains("\"replace\""));
        assert!(!policy.contains("web_fetch") && !policy.contains("google_web_search"));
        let regex_line = policy.lines().find(|l| l.starts_with("commandRegex")).unwrap();
        for wanted in ["git status", "cargo test \\\\-\\\\-quiet", "npm run build"] {
            assert!(regex_line.contains(wanted), "{wanted} in {regex_line}");
        }
        assert!(
            regex_line.contains("[^;&|<>`$"),
            "no chaining or redirection: {regex_line}"
        );
    }

    #[test]
    fn settings_cap_turns_and_keep_yolo_off() {
        let agent = agent(GeminiConfig {
            sandbox: Some("docker".into()),
            ..Default::default()
        });
        let task = AgentTask {
            max_turns: 12,
            ..Default::default()
        };
        let s = agent.settings(&task);
        assert_eq!(s["model"]["maxSessionTurns"], 12);
        assert_eq!(s["security"]["disableYoloMode"], true);
        assert_eq!(s["tools"]["sandbox"], "docker");
        let args = agent.arguments(&task, Path::new("/t/p.toml")).join(" ");
        for wanted in [
            "--output-format json",
            "--approval-mode default",
            "--admin-policy /t/p.toml",
            "--allowed-mcp-server-names ronin-none",
            "--sandbox",
        ] {
            assert!(args.contains(wanted), "{wanted} in {args}");
        }
        assert!(!args.contains("yolo"));
    }

    #[test]
    fn parses_results() {
        let ok = json!({
            "response": "Changed it.\n```json\n{\"summary\": \"lowered the limit\"}\n```",
            "stats": {
                "models": { "gemini-2.5-pro": {
                    "api": { "totalRequests": 6 },
                    "tokens": { "prompt": 9000, "candidates": 400, "cached": 5000, "thoughts": 100 }
                }},
                "tools": { "totalDecisions": { "accept": 3, "reject": 2 } }
            }
        });
        let pricing = Some(Pricing {
            input_per_mtok: 1.0,
            output_per_mtok: 10.0,
        });
        let out = outcome(&ok, Some(0), "gemini".into(), pricing);
        assert!(out.ok);
        assert_eq!(out.report.unwrap()["summary"], "lowered the limit");
        assert_eq!((out.usage.prompt_tokens, out.usage.completion_tokens), (4000, 500));
        assert_eq!(out.cost, Usd::from_dollars(0.009));
        assert_eq!(
            (out.turns, out.model.as_str(), out.denied.len()),
            (6, "gemini-2.5-pro", 2)
        );

        let capped = outcome(&json!({"response": ""}), Some(53), "gemini".into(), None);
        assert_eq!((capped.ok, capped.end.as_str()), (false, "error_max_turns"));
        let failed = outcome(
            &json!({"error": {"type": "ApiError", "message": "quota exceeded"}}),
            Some(1),
            "gemini".into(),
            None,
        );
        assert_eq!(
            (failed.end.as_str(), failed.result.as_str()),
            ("error", "quota exceeded")
        );
        assert!(parse_result("Loaded cached credentials.\n{\"response\": \"x\"}").is_some());
    }
}
