//! `CodexAgent`: the OpenAI Codex CLI (`codex exec`) as a coding engine.
//!
//! One invocation is `codex exec` in the worktree, with the task on stdin, JSON Lines events on
//! stdout and the final message written to a file. What Ronin pins down on every run:
//!
//! * **Sandbox:** `--sandbox workspace-write`: writes only inside the worktree, no network (the
//!   CLI's default for that mode, set explicitly with `sandbox_workspace_write.network_access`).
//!   `approval_policy = "never"`, so nothing escalates out of the sandbox. Web search is off.
//!   Codex has no per-command allow list: its sandbox is the limit, and the worktree's git
//!   metadata lives outside it, so it cannot commit. Ronin's diff checks apply as for any agent.
//! * **Isolation:** `--ignore-user-config` and `--ignore-rules` (the user's personal config,
//!   profiles and exec rules stay out), `--ephemeral` (no session saved).
//! * **Environment:** cleared down to toolchain variables. Auth is the user's Codex login, or the
//!   `openai_api_key` secret passed as `CODEX_API_KEY`.
//! * **Caps:** a wall-clock timeout. Codex has no turn or cost flag; with `pricing` set, Ronin
//!   charges the run from the reported tokens.
//! * **Report:** `--output-schema` makes the final message the JSON report.

use std::path::Path;

use async_trait::async_trait;
use ronin_core::budget::Usd;
use ronin_core::secret::{Redactor, Secret};
use ronin_core::traits::agent::{AgentOutcome, AgentTask, CodingAgent};
use ronin_core::traits::llm::TokenUsage;
use ronin_core::traits::scm::Worktree;
use ronin_core::workspace::tail;
use ronin_core::{Result, RoninError};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::process::Command;

use crate::common::{self, Pricing, RunDir};

/// Where the CLI keeps its config and login.
const AGENT_ENV: &[&str] = &["CODEX_HOME", "SHELL"];

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CodexAuth {
    /// The developer's own `codex login` (ChatGPT plan or saved key) on this machine.
    #[default]
    Login,
    /// The `openai_api_key` secret, passed as `CODEX_API_KEY`.
    ApiKey,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct CodexConfig {
    /// The CLI: `codex`, or a full path.
    pub command: String,
    /// Arguments placed before `exec` (a wrapper script, `npx` package name…).
    pub args: Vec<String>,
    /// A model name for `--model`. Unset: the CLI's default.
    pub model: Option<String>,
    pub timeout_secs: u64,
    pub auth: CodexAuth,
    /// USD per million tokens, to charge runs to the budget (Codex reports tokens, not cost).
    pub pricing: Option<Pricing>,
    /// Extra environment variable names passed through (a proxy, Azure settings…).
    pub pass_env: Vec<String>,
    /// Extra `-c key=value` overrides, applied after Ronin's own.
    pub config: Vec<String>,
}

impl Default for CodexConfig {
    fn default() -> Self {
        Self {
            command: "codex".into(),
            args: Vec::new(),
            model: None,
            timeout_secs: 1_800,
            auth: CodexAuth::Login,
            pricing: None,
            pass_env: Vec::new(),
            config: Vec::new(),
        }
    }
}

/// `-c` overrides Ronin always sets. The sandbox itself is the `--sandbox` flag.
pub const PINNED_CONFIG: &[&str] = &[
    "approval_policy=\"never\"",
    "sandbox_workspace_write.network_access=false",
    "web_search=\"disabled\"",
];

pub struct CodexAgent {
    config: CodexConfig,
    api_key: Option<Secret>,
    redactor: Redactor,
}

impl CodexAgent {
    pub fn new(config: CodexConfig, api_key: Option<Secret>) -> Result<Self> {
        if config.command.trim().is_empty() || config.timeout_secs == 0 {
            return Err(RoninError::Config(
                "codex: set `command` and a positive `timeout_secs`".into(),
            ));
        }
        let api_key = api_key.filter(|k| !k.is_empty());
        if config.auth == CodexAuth::ApiKey && api_key.is_none() {
            return Err(RoninError::Config(
                "codex: auth = \"api_key\" needs the openai_api_key secret".into(),
            ));
        }
        if let Some(bad) = config.config.iter().find(|c| {
            let key = c.split('=').next().unwrap_or_default().trim();
            key == "sandbox_mode" || key == "approval_policy" || key.starts_with("sandbox_workspace_write")
        }) {
            return Err(RoninError::Config(format!(
                "codex: `{bad}` would loosen the sandbox Ronin runs Codex in; remove it from [agents.codex] config"
            )));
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

    /// The command line after the program; the prompt goes on stdin (`-`).
    pub fn arguments(
        &self,
        task: &AgentTask,
        worktree: &Path,
        last_message: &Path,
        schema: Option<&Path>,
    ) -> Vec<String> {
        let mut args = self.config.args.clone();
        args.extend([
            "exec".to_string(),
            "--json".into(),
            "--sandbox".into(),
            "workspace-write".into(),
            "--ignore-user-config".into(),
            "--ignore-rules".into(),
            "--ephemeral".into(),
            "--color".into(),
            "never".into(),
            "--cd".into(),
            worktree.display().to_string(),
            "--output-last-message".into(),
            last_message.display().to_string(),
        ]);
        for pair in PINNED_CONFIG
            .iter()
            .map(|s| (*s).to_string())
            .chain(self.config.config.iter().cloned())
        {
            args.extend(["-c".into(), pair]);
        }
        if let Some(schema) = schema {
            args.extend(["--output-schema".into(), schema.display().to_string()]);
        }
        if let Some(model) = task.model.as_ref().or(self.config.model.as_ref()) {
            args.extend(["--model".into(), model.clone()]);
        }
        args.push("-".into());
        args
    }

    fn command(&self, dir: &Path) -> Command {
        let mut command = common::scrubbed(&self.config.command, dir, AGENT_ENV, &self.config.pass_env);
        if let (CodexAuth::ApiKey, Some(key)) = (self.config.auth, &self.api_key) {
            command.env("CODEX_API_KEY", key.expose());
        }
        command
    }
}

/// What the JSON Lines stream said.
#[derive(Debug, Default)]
struct Events {
    usage: TokenUsage,
    steps: u32,
    failed: Option<String>,
    messages: Vec<String>,
    declined: Vec<String>,
    completed: bool,
}

fn read_events(stdout: &str) -> Events {
    let mut ev = Events::default();
    let n = |v: &Value, k: &str| v.get(k).and_then(Value::as_u64).unwrap_or(0);
    for line in stdout.lines().filter(|l| l.trim_start().starts_with('{')) {
        let Ok(event) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        match event.get("type").and_then(Value::as_str).unwrap_or_default() {
            "turn.completed" => {
                ev.completed = true;
                if let Some(u) = event.get("usage") {
                    // Cached input is billed far lower and would dwarf the token budget: left out,
                    // as for Claude Code.
                    ev.usage.prompt_tokens += n(u, "input_tokens").saturating_sub(n(u, "cached_input_tokens"));
                    ev.usage.completion_tokens += n(u, "output_tokens") + n(u, "reasoning_output_tokens");
                }
            }
            "turn.failed" => {
                ev.failed = Some(
                    event
                        .pointer("/error/message")
                        .and_then(Value::as_str)
                        .unwrap_or("turn failed")
                        .to_string(),
                );
            }
            "error" => {
                if let Some(message) = event.get("message").and_then(Value::as_str) {
                    ev.failed.get_or_insert_with(|| message.to_string());
                }
            }
            "item.completed" => {
                let item = event.get("item").cloned().unwrap_or_default();
                let kind = item.get("type").and_then(Value::as_str).unwrap_or_default();
                if kind != "reasoning" {
                    ev.steps += 1;
                }
                match kind {
                    "agent_message" => {
                        if let Some(text) = item.get("text").and_then(Value::as_str) {
                            ev.messages.push(text.to_string());
                        }
                    }
                    "command_execution" if item.get("status").and_then(Value::as_str) == Some("declined") => {
                        let command = item.get("command").and_then(Value::as_str).unwrap_or("command");
                        ev.declined.push(format!("shell: {}", tail(command, 200)));
                    }
                    _ => {}
                }
            }
            _ => {}
        }
    }
    ev
}

#[async_trait]
impl CodingAgent for CodexAgent {
    fn name(&self) -> &str {
        "codex"
    }

    async fn run(&self, worktree: &Worktree, task: &AgentTask) -> Result<AgentOutcome> {
        let dir = RunDir::create().await?;
        let last = dir.path("last-message.txt");
        let schema = if task.report_schema.is_null() {
            None
        } else {
            Some(dir.write("report-schema.json", &task.report_schema.to_string()).await?)
        };
        // Codex has no separate system prompt option: Ronin's rules lead the prompt.
        let prompt = common::compose_prompt(&task.rules, &task.prompt, None);
        let mut command = self.command(&worktree.path);
        command.args(self.arguments(task, &worktree.path, &last, schema.as_deref()));
        let output = common::run_to_end(
            "codex",
            &self.config.command,
            command,
            Some(&prompt),
            self.config.timeout_secs,
        )
        .await?;
        let stdout = String::from_utf8_lossy(&output.stdout);
        let events = read_events(&stdout);
        let final_message = tokio::fs::read_to_string(&last)
            .await
            .ok()
            .filter(|t| !t.trim().is_empty())
            .or_else(|| events.messages.last().cloned());
        if final_message.is_none() && !events.completed && events.failed.is_none() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            let detail = if stderr.trim().is_empty() { stdout } else { stderr };
            return Err(RoninError::provider(
                "codex",
                format!(
                    "exited with {} and no result: {}",
                    output.status,
                    self.redactor.scrub(&tail(detail.trim(), 1_500))
                ),
            ));
        }
        let message = final_message.unwrap_or_default().trim().to_string();
        let report = serde_json::from_str::<Value>(&message)
            .ok()
            .filter(Value::is_object)
            .or_else(|| common::json_report(&message));
        let ok = output.status.success() && events.failed.is_none() && events.completed;
        Ok(AgentOutcome {
            ok,
            end: match (&events.failed, ok) {
                (Some(_), _) => "turn_failed".into(),
                (None, true) => "success".into(),
                (None, false) => format!("exit_{}", output.status.code().unwrap_or(-1)),
            },
            result: events.failed.clone().map_or(message, |e| self.redactor.scrub(&e)),
            report,
            cost: self.config.pricing.map_or(Usd::ZERO, |p| p.estimate(&events.usage)),
            usage: events.usage,
            turns: events.steps,
            model: task
                .model
                .clone()
                .or_else(|| self.config.model.clone())
                .unwrap_or_else(|| "codex".into()),
            denied: events.declined,
        })
    }

    fn reads_on_its_own(&self) -> Vec<String> {
        vec!["AGENTS.md".into()]
    }

    async fn health(&self) -> Result<String> {
        let mut command = self.command(&std::env::temp_dir());
        command.args(&self.config.args);
        common::version("codex", &self.config.command, command).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn configuration_is_checked() {
        let api = CodexConfig {
            auth: CodexAuth::ApiKey,
            ..Default::default()
        };
        assert!(
            CodexAgent::new(api.clone(), None).is_err(),
            "api_key auth needs the key"
        );
        assert!(CodexAgent::new(api, Some(Secret::new("sk-x-0123456789"))).is_ok());
        for loosen in [
            "sandbox_mode=\"danger-full-access\"",
            "approval_policy=\"on-request\"",
            "sandbox_workspace_write.network_access=true",
        ] {
            let config = CodexConfig {
                config: vec![loosen.into()],
                ..Default::default()
            };
            assert!(CodexAgent::new(config, None).is_err(), "{loosen} is refused");
        }
    }

    #[test]
    fn the_command_line_pins_the_sandbox() {
        let agent = CodexAgent::new(CodexConfig::default(), None).unwrap();
        let task = AgentTask {
            model: Some("gpt-5-codex".into()),
            ..Default::default()
        };
        let args = agent.arguments(
            &task,
            Path::new("/w"),
            Path::new("/t/last.txt"),
            Some(Path::new("/t/s.json")),
        );
        let joined = args.join(" ");
        for expected in [
            "exec --json --sandbox workspace-write --ignore-user-config --ignore-rules --ephemeral",
            "-c approval_policy=\"never\"",
            "-c sandbox_workspace_write.network_access=false",
            "-c web_search=\"disabled\"",
            "--output-schema /t/s.json",
            "--model gpt-5-codex",
        ] {
            assert!(joined.contains(expected), "{expected} in {joined}");
        }
        assert_eq!(
            args.last().map(String::as_str),
            Some("-"),
            "the prompt comes from stdin"
        );
        assert!(!joined.contains("danger") && !joined.contains("yolo"));
    }

    #[test]
    fn events_give_usage_steps_and_failures() {
        let stream = [
            r#"{"type":"thread.started","thread_id":"t"}"#,
            r#"{"type":"item.completed","item":{"id":"1","type":"reasoning","text":"…"}}"#,
            r#"{"type":"item.completed","item":{"id":"2","type":"command_execution","command":"cargo test","status":"completed","exit_code":0}}"#,
            r#"{"type":"item.completed","item":{"id":"3","type":"command_execution","command":"curl x","status":"declined"}}"#,
            r#"{"type":"item.completed","item":{"id":"4","type":"agent_message","text":"{\"summary\":\"done\"}"}}"#,
            r#"{"type":"turn.completed","usage":{"input_tokens":1000,"cached_input_tokens":800,"output_tokens":50,"reasoning_output_tokens":25}}"#,
        ]
        .join("\n");
        let ev = read_events(&stream);
        assert!(ev.completed && ev.failed.is_none());
        assert_eq!(ev.steps, 3);
        assert_eq!((ev.usage.prompt_tokens, ev.usage.completion_tokens), (200, 75));
        assert_eq!(ev.declined, ["shell: curl x"]);
        assert_eq!(ev.messages, ["{\"summary\":\"done\"}"]);

        let failed = read_events(r#"{"type":"turn.failed","error":{"message":"usage limit reached"}}"#);
        assert_eq!(failed.failed.as_deref(), Some("usage limit reached"));
    }
}
