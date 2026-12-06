//! `AiderAgent`: Aider (`aider --message-file`) as a coding engine.
//!
//! One invocation sends one message to Aider in the worktree and exits. Aider edits files only;
//! everything around it is pinned off on every run:
//!
//! * **No git, no shell:** `--no-auto-commits`, `--no-dirty-commits`, `--no-gitignore` (Ronin
//!   commits), `--no-suggest-shell-commands`, `--no-auto-lint`, `--no-auto-test`,
//!   `--no-notifications`. It cannot run the project's commands; Ronin runs them and sends
//!   failures back on the next attempt.
//! * **No network beyond the model:** `--no-check-update`, `--no-analytics`, `--no-detect-urls`,
//!   `--disable-playwright`.
//! * **Isolation:** Ronin's own empty config and env files, history files outside the worktree.
//!   Aider also reads settings from the repository itself (`.env`, `.aider.conf.yml`, model
//!   settings), which could redirect the model API and the key with it, so a worktree carrying
//!   any of them is refused unless `trust_repo_config` is set.
//! * **Environment:** cleared down to toolchain variables, plus the provider keys listed in
//!   `keys` from Ronin's secrets (or names in `pass_env`).
//! * **Caps:** a wall-clock timeout. Cost is read from Aider's own token report, or estimated
//!   from `pricing`.
//! * **Report:** asked for as a fenced JSON block at the end of the reply.

use std::path::Path;
use std::sync::LazyLock;

use async_trait::async_trait;
use ronin_core::budget::Usd;
use ronin_core::secret::{Redactor, Secret};
use ronin_core::traits::agent::{AgentOutcome, AgentTask, CodingAgent};
use ronin_core::traits::llm::TokenUsage;
use ronin_core::traits::scm::Worktree;
use ronin_core::workspace::tail;
use ronin_core::{Result, RoninError};
use serde::{Deserialize, Serialize};
use tokio::process::Command;

use crate::common::{self, Pricing, RunDir};

/// Files in a repository that change how Aider behaves or where it sends requests.
pub const REPO_CONFIG_FILES: &[&str] = &[
    ".env",
    ".aider.conf.yml",
    ".aider.conf.yaml",
    ".aider.model.settings.yml",
    ".aider.model.metadata.json",
];

/// The flags that keep Aider to editing files.
pub const PINNED_FLAGS: &[&str] = &[
    "--yes-always",
    "--no-auto-commits",
    "--no-dirty-commits",
    "--no-gitignore",
    "--no-suggest-shell-commands",
    "--no-auto-lint",
    "--no-auto-test",
    "--no-notifications",
    "--no-check-update",
    "--no-analytics",
    "--no-show-release-notes",
    "--no-detect-urls",
    "--disable-playwright",
    "--no-restore-chat-history",
    "--no-pretty",
    "--no-stream",
    "--no-fancy-input",
];

/// Ronin secrets Aider can be given as model provider keys.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AiderKey {
    /// `openai_api_key` → `OPENAI_API_KEY`.
    Openai,
    /// `anthropic_api_key` → `ANTHROPIC_API_KEY`.
    Anthropic,
}

impl AiderKey {
    pub fn env(self) -> &'static str {
        match self {
            AiderKey::Openai => "OPENAI_API_KEY",
            AiderKey::Anthropic => "ANTHROPIC_API_KEY",
        }
    }

    pub fn secret_name(self) -> &'static str {
        match self {
            AiderKey::Openai => "openai_api_key",
            AiderKey::Anthropic => "anthropic_api_key",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct AiderConfig {
    /// The CLI: `aider`, or a full path.
    pub command: String,
    /// Arguments placed before Ronin's own.
    pub args: Vec<String>,
    /// `--model`, e.g. `sonnet`, `gpt-5`, `deepseek/deepseek-chat`. Unset: Aider's default.
    pub model: Option<String>,
    /// `--edit-format` (`diff`, `whole`, `udiff`…). Unset: the model's default.
    pub edit_format: Option<String>,
    /// `--map-tokens`: the repository map's size (0 turns it off).
    pub map_tokens: Option<u32>,
    pub timeout_secs: u64,
    /// Ronin secrets passed as provider keys.
    pub keys: Vec<AiderKey>,
    /// USD per million tokens, used when Aider prints no cost.
    pub pricing: Option<Pricing>,
    /// Extra environment variable names passed through (other providers' keys, a proxy…).
    pub pass_env: Vec<String>,
    /// Let Aider read the repository's own `.env` and `.aider.*` settings.
    pub trust_repo_config: bool,
}

impl Default for AiderConfig {
    fn default() -> Self {
        Self {
            command: "aider".into(),
            args: Vec::new(),
            model: None,
            edit_format: None,
            map_tokens: None,
            timeout_secs: 1_800,
            keys: Vec::new(),
            pricing: None,
            pass_env: Vec::new(),
            trust_repo_config: false,
        }
    }
}

pub struct AiderAgent {
    config: AiderConfig,
    keys: Vec<(AiderKey, Secret)>,
    redactor: Redactor,
}

impl AiderAgent {
    /// `secrets` gives each listed key's value, when Ronin has it.
    pub fn new(config: AiderConfig, secrets: impl Fn(AiderKey) -> Option<Secret>) -> Result<Self> {
        if config.command.trim().is_empty() || config.timeout_secs == 0 {
            return Err(RoninError::Config(
                "aider: set `command` and a positive `timeout_secs`".into(),
            ));
        }
        let mut keys = Vec::new();
        let mut redactor = Redactor::new();
        for key in &config.keys {
            let secret = secrets(*key).filter(|s| !s.is_empty()).ok_or_else(|| {
                RoninError::Config(format!(
                    "aider: keys lists `{}` but the {} secret is not set",
                    serde_json::to_value(key)
                        .ok()
                        .and_then(|v| v.as_str().map(str::to_string))
                        .unwrap_or_default(),
                    key.secret_name()
                ))
            })?;
            redactor.add_secret(&secret);
            keys.push((*key, secret));
        }
        Ok(Self { config, keys, redactor })
    }

    /// Repository files that would change Aider's behaviour, when not trusted.
    pub fn untrusted_config(&self, worktree: &Path) -> Vec<String> {
        if self.config.trust_repo_config {
            return Vec::new();
        }
        REPO_CONFIG_FILES
            .iter()
            .filter(|f| worktree.join(f).exists())
            .map(|f| (*f).to_string())
            .collect()
    }

    /// The command line; `dir` holds the run's config, env, history and message files.
    pub fn arguments(&self, task: &AgentTask, dir: &Path) -> Vec<String> {
        let mut args = self.config.args.clone();
        args.extend(PINNED_FLAGS.iter().map(|f| (*f).to_string()));
        let path = |name: &str| dir.join(name).display().to_string();
        args.extend([
            "--config".into(),
            path("aider.conf.yml"),
            "--env-file".into(),
            path("aider.env"),
            "--chat-history-file".into(),
            path("chat.history.md"),
            "--input-history-file".into(),
            path("input.history"),
            "--message-file".into(),
            path("message.md"),
        ]);
        if let Some(model) = task.model.as_ref().or(self.config.model.as_ref()) {
            args.extend(["--model".into(), model.clone()]);
        }
        if let Some(format) = &self.config.edit_format {
            args.extend(["--edit-format".into(), format.clone()]);
        }
        if let Some(tokens) = self.config.map_tokens {
            args.extend(["--map-tokens".into(), tokens.to_string()]);
        }
        args
    }

    fn command(&self, dir: &Path) -> Command {
        let mut command = common::scrubbed(&self.config.command, dir, &[], &self.config.pass_env);
        command.env("PYTHONIOENCODING", "utf-8");
        for (key, secret) in &self.keys {
            command.env(key.env(), secret.expose());
        }
        command
    }
}

/// `4.2k` → 4200, `1,234` → 1234, `1.1M` → 1100000.
fn count(text: &str) -> u64 {
    let t = text.trim().replace(',', "");
    let (num, scale) = match t.chars().last() {
        Some('k' | 'K') => (&t[..t.len() - 1], 1_000.0),
        Some('m' | 'M') => (&t[..t.len() - 1], 1_000_000.0),
        _ => (t.as_str(), 1.0),
    };
    num.parse::<f64>().map_or(0, |n| (n * scale).round() as u64)
}

/// Aider's per-message report: `Tokens: 4.2k sent, 312 received. Cost: $0.01 message, $0.02 session.`
/// Returns the summed tokens, the number of model calls and the last session cost.
fn read_usage(output: &str) -> (TokenUsage, u32, Option<Usd>) {
    static TOKENS: LazyLock<regex::Regex> = LazyLock::new(|| {
        regex::Regex::new(r"Tokens: ([\d.,]+[kKmM]?) sent(?:, [^,\n]+)*?, ([\d.,]+[kKmM]?) received")
            .expect("valid regex")
    });
    static COST: LazyLock<regex::Regex> =
        LazyLock::new(|| regex::Regex::new(r"Cost: \$([\d.]+) message, \$([\d.]+) session").expect("valid regex"));
    let mut usage = TokenUsage::default();
    let mut calls = 0;
    for c in TOKENS.captures_iter(output) {
        usage.prompt_tokens += count(&c[1]);
        usage.completion_tokens += count(&c[2]);
        calls += 1;
    }
    let cost = COST
        .captures_iter(output)
        .last()
        .and_then(|c| c[2].parse::<f64>().ok())
        .map(Usd::from_dollars);
    (usage, calls, cost)
}

#[async_trait]
impl CodingAgent for AiderAgent {
    fn name(&self) -> &str {
        "aider"
    }

    async fn run(&self, worktree: &Worktree, task: &AgentTask) -> Result<AgentOutcome> {
        let untrusted = self.untrusted_config(&worktree.path);
        if !untrusted.is_empty() {
            return Err(RoninError::Config(format!(
                "aider: the repository carries {} which Aider would apply (they can change the model API it \
                 sends your key to); remove them, or set [agents.aider] trust_repo_config = true if you trust them",
                untrusted.join(", ")
            )));
        }
        let dir = RunDir::create().await?;
        dir.write("aider.conf.yml", "# Ronin: no settings beyond the command line.\n")
            .await?;
        dir.write("aider.env", "").await?;
        let message = common::compose_prompt(&task.rules, &task.prompt, Some(&task.report_schema));
        dir.write("message.md", &message).await?;
        let mut command = self.command(&worktree.path);
        command.args(self.arguments(task, dir.root()));
        let output = common::run_to_end("aider", &self.config.command, command, None, self.config.timeout_secs).await?;
        let stdout = String::from_utf8_lossy(&output.stdout).to_string();
        let stderr = String::from_utf8_lossy(&output.stderr).to_string();
        let (usage, calls, reported) = read_usage(&format!("{stdout}\n{stderr}"));
        if calls == 0 && !output.status.success() {
            let detail = if stderr.trim().is_empty() { &stdout } else { &stderr };
            return Err(RoninError::provider(
                "aider",
                format!(
                    "exited with {} before any model call: {}",
                    output.status,
                    self.redactor.scrub(&tail(detail.trim(), 1_500))
                ),
            ));
        }
        let ok = output.status.success();
        Ok(AgentOutcome {
            ok,
            end: if ok {
                "success".into()
            } else {
                format!("exit_{}", output.status.code().unwrap_or(-1))
            },
            report: common::json_report(&stdout),
            result: self.redactor.scrub(&tail(stdout.trim(), 4_000)),
            cost: reported
                .or_else(|| self.config.pricing.map(|p| p.estimate(&usage)))
                .unwrap_or(Usd::ZERO),
            usage,
            turns: calls,
            model: task
                .model
                .clone()
                .or_else(|| self.config.model.clone())
                .unwrap_or_else(|| "aider".into()),
            denied: Vec::new(),
        })
    }

    async fn health(&self) -> Result<String> {
        let mut command = self.command(&std::env::temp_dir());
        command.args(&self.config.args);
        common::version("aider", &self.config.command, command).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keys_must_exist() {
        let config = AiderConfig {
            keys: vec![AiderKey::Anthropic],
            ..Default::default()
        };
        assert!(AiderAgent::new(config.clone(), |_| None).is_err());
        assert!(AiderAgent::new(config, |_| Some(Secret::new("sk-ant-0123456789"))).is_ok());
    }

    #[test]
    fn the_command_line_keeps_aider_to_edits() {
        let agent = AiderAgent::new(
            AiderConfig {
                model: Some("sonnet".into()),
                map_tokens: Some(2048),
                ..Default::default()
            },
            |_| None,
        )
        .unwrap();
        let args = agent.arguments(&AgentTask::default(), Path::new("/t")).join(" ");
        for wanted in PINNED_FLAGS
            .iter()
            .copied()
            .chain(["--model sonnet", "--map-tokens 2048", "--message-file "])
        {
            assert!(args.contains(wanted), "{wanted} in {args}");
        }
        assert!(
            !args.contains("--analytics-disable"),
            "that would change the user's global setting"
        );
        assert!(!args.contains("--commit") && !args.contains("--test-cmd") && !args.contains("--load"));
    }

    #[test]
    fn repository_settings_are_refused_unless_trusted() {
        let dir = std::env::temp_dir().join(format!("ronin-aider-{}", uuid::Uuid::now_v7()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join(".aider.model.settings.yml"), "- name: x\n").unwrap();
        let strict = AiderAgent::new(AiderConfig::default(), |_| None).unwrap();
        assert_eq!(strict.untrusted_config(&dir), [".aider.model.settings.yml"]);
        let trusting = AiderAgent::new(
            AiderConfig {
                trust_repo_config: true,
                ..Default::default()
            },
            |_| None,
        )
        .unwrap();
        assert!(trusting.untrusted_config(&dir).is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn usage_and_cost_come_from_aiders_report() {
        let out = "Applied edit to src/lib.rs\n\
                   Tokens: 4.2k sent, 312 received. Cost: $0.02 message, $0.02 session.\n\
                   Tokens: 1,100 sent, 1.5k cache write, 1k received. Cost: $0.01 message, $0.03 session.\n";
        let (usage, calls, cost) = read_usage(out);
        assert_eq!((usage.prompt_tokens, usage.completion_tokens, calls), (5_300, 1_312, 2));
        assert_eq!(cost, Some(Usd::from_dollars(0.03)));
        assert_eq!(read_usage("nothing").1, 0);
        assert_eq!(count("1.1M"), 1_100_000);
    }
}
