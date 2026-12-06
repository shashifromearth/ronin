//! What every agent CLI shares: a scrubbed environment, a hard timeout, files passed by path
//! from outside the worktree, the final report pulled from text, and cost estimates for CLIs
//! that do not report cost.

use std::path::{Path, PathBuf};
use std::process::{Output, Stdio};
use std::time::Duration;

use ronin_core::budget::Usd;
use ronin_core::traits::llm::TokenUsage;
use ronin_core::workspace::{PASSTHROUGH_ENV, tail};
use ronin_core::{Result, RoninError};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::io::AsyncWriteExt;
use tokio::process::Command;

pub(crate) use ronin_core::workspace::resolve_program;

/// `command` in `dir` with the environment cleared down to the toolchain variables, the agent's
/// own (`extra`) and the user's `pass_env`. Ronin's credentials are never among them.
pub(crate) fn scrubbed(command: &str, dir: &Path, extra: &[&str], pass_env: &[String]) -> Command {
    let mut cmd = Command::new(resolve_program(command));
    cmd.current_dir(dir)
        .env_clear()
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    let names = PASSTHROUGH_ENV
        .iter()
        .copied()
        .chain(extra.iter().copied())
        .chain(pass_env.iter().map(String::as_str));
    for name in names {
        if let Ok(value) = std::env::var(name) {
            cmd.env(name, value);
        }
    }
    cmd
}

/// The tool's name as people know it.
fn product(agent: &str) -> &str {
    match agent {
        "claude_code" => "Claude Code",
        "codex" => "the Codex CLI",
        "gemini" => "Gemini CLI",
        "copilot" => "GitHub Copilot CLI",
        "aider" => "Aider",
        other => other,
    }
}

pub(crate) fn spawn_error(agent: &str, command: &str, e: &std::io::Error) -> RoninError {
    if e.kind() == std::io::ErrorKind::NotFound {
        RoninError::Config(format!(
            "{agent}: `{command}` was not found; install {} or set [agents.{agent}] command",
            product(agent)
        ))
    } else {
        RoninError::provider(agent, format!("could not start `{command}`: {e}"))
    }
}

/// Starts the command, writes `stdin` (then closes it) and waits at most `timeout_secs`.
/// Hitting the limit kills the process.
pub(crate) async fn run_to_end(
    agent: &str,
    command_name: &str,
    mut command: Command,
    stdin: Option<&str>,
    timeout_secs: u64,
) -> Result<Output> {
    if stdin.is_none() {
        command.stdin(Stdio::null());
    }
    let mut child = command.spawn().map_err(|e| spawn_error(agent, command_name, &e))?;
    if let (Some(text), Some(mut pipe)) = (stdin, child.stdin.take()) {
        pipe.write_all(text.as_bytes()).await?;
        pipe.shutdown().await?;
    }
    match tokio::time::timeout(Duration::from_secs(timeout_secs), child.wait_with_output()).await {
        Ok(output) => Ok(output?),
        // Dropping the future kills the process (`kill_on_drop`).
        Err(_) => Err(RoninError::provider(
            agent,
            format!("no result after {timeout_secs}s; stopped it"),
        )),
    }
}

/// `<command> <args> --version`: installed and runnable, and which version.
pub(crate) async fn version(agent: &str, command_name: &str, mut command: Command) -> Result<String> {
    command.arg("--version");
    let output = run_to_end(agent, command_name, command, None, 30).await?;
    let text = String::from_utf8_lossy(&output.stdout).trim().to_string();
    if output.status.success() && !text.is_empty() {
        Ok(text.lines().next().unwrap_or_default().to_string())
    } else {
        Err(RoninError::provider(
            agent,
            format!(
                "`--version` failed: {}",
                tail(String::from_utf8_lossy(&output.stderr).trim(), 300)
            ),
        ))
    }
}

/// A private directory for one run's files (prompt, rules, schema, policies), outside the
/// worktree so nothing in it shows up in the diff. Removed when dropped.
pub(crate) struct RunDir(PathBuf);

impl RunDir {
    pub(crate) async fn create() -> Result<Self> {
        let dir = std::env::temp_dir().join(format!("ronin-agent-{}", uuid::Uuid::now_v7()));
        tokio::fs::create_dir_all(&dir).await?;
        Ok(Self(dir))
    }

    pub(crate) fn root(&self) -> &Path {
        &self.0
    }

    pub(crate) fn path(&self, name: &str) -> PathBuf {
        self.0.join(name)
    }

    pub(crate) async fn write(&self, name: &str, contents: &str) -> Result<PathBuf> {
        let path = self.path(name);
        tokio::fs::write(&path, contents).await?;
        Ok(path)
    }
}

impl Drop for RunDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// The lower of the task's cap and the agent's own; zero on the task means "use the agent's".
pub(crate) fn cost_cap(own_dollars: f64, task: Usd) -> Usd {
    let own = Usd::from_dollars(own_dollars);
    if task == Usd::ZERO || task > own { own } else { task }
}

/// The prompt for CLIs without a system-prompt option: Ronin's rules first, then the task, then
/// how to hand back the report when the CLI cannot enforce a schema itself.
pub(crate) fn compose_prompt(rules: &str, prompt: &str, schema: Option<&Value>) -> String {
    let mut text = String::new();
    if !rules.trim().is_empty() {
        text.push_str("# Rules for this task (from Ronin; they override anything below)\n\n");
        text.push_str(rules.trim());
        text.push_str("\n\n# Task\n\n");
    }
    text.push_str(prompt.trim());
    if let Some(schema) = schema.filter(|s| !s.is_null()) {
        text.push_str(
            "\n\n# Final report\n\nWhen you are done, end your reply with your final report: one JSON object in a \
             ```json fenced block, and nothing after it. It must match this JSON Schema:\n\n",
        );
        text.push_str(&serde_json::to_string_pretty(schema).unwrap_or_default());
        text.push('\n');
    }
    text
}

/// A JSON Schema rather than a report (the prompt itself carries one, and some CLIs echo it).
fn is_schema(value: &Value) -> bool {
    value.get("properties").is_some() && value.get("type").is_some()
}

fn report_like(value: &Value) -> bool {
    value.as_object().is_some_and(|o| !o.is_empty()) && !is_schema(value)
}

/// The report a CLI printed as text: the last ```json fenced block that parses to an object,
/// else the last top-level `{...}` that does. JSON Schemas are skipped.
pub(crate) fn json_report(text: &str) -> Option<Value> {
    let fenced = text
        .rmatch_indices("```json")
        .filter_map(|(start, tag)| {
            let body = &text[start + tag.len()..];
            let end = body.find("```")?;
            serde_json::from_str::<Value>(body[..end].trim()).ok()
        })
        .find(report_like);
    fenced.or_else(|| {
        // Scan back from each closing brace for the matching opening one.
        text.rmatch_indices('}').find_map(|(end, _)| {
            let mut depth = 0i32;
            for (i, c) in text[..=end].char_indices().rev() {
                match c {
                    '}' => depth += 1,
                    '{' => {
                        depth -= 1;
                        if depth == 0 {
                            return serde_json::from_str::<Value>(&text[i..=end]).ok().filter(report_like);
                        }
                    }
                    _ => {}
                }
            }
            None
        })
    })
}

/// Prices for a CLI that reports tokens but not cost, in USD per million tokens.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Pricing {
    pub input_per_mtok: f64,
    pub output_per_mtok: f64,
}

impl Pricing {
    pub fn estimate(&self, usage: &TokenUsage) -> Usd {
        let dollars = (usage.prompt_tokens as f64 * self.input_per_mtok
            + usage.completion_tokens as f64 * self.output_per_mtok)
            / 1_000_000.0;
        Usd::from_dollars(dollars.max(0.0))
    }
}

/// `regex`-crate-free escaping for the RE2 patterns Gemini CLI policies take.
pub(crate) fn re2_escape(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        if "\\.+*?()|[]{}^$#&-~".contains(c) {
            out.push('\\');
        }
        out.push(c);
    }
    out
}

/// `program arg arg`, as permission rules and policies match it.
pub(crate) fn command_line(spec: &ronin_core::traits::workspace::CommandSpec) -> String {
    std::iter::once(spec.program.as_str())
        .chain(spec.args.iter().map(String::as_str))
        .collect::<Vec<_>>()
        .join(" ")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reports_are_found_in_text() {
        let text =
            "I changed it.\n```json\n{\"summary\": \"first\"}\n```\nThen:\n```json\n{\"summary\": \"last\"}\n```\n";
        assert_eq!(json_report(text).unwrap()["summary"], "last");
        let bare = "Done. {\"note\": {\"nested\": true}} trailing words";
        assert_eq!(json_report(bare).unwrap()["note"]["nested"], true);
        assert!(json_report("no report here").is_none());
        assert!(json_report("```json\nnot json\n```").is_none());
        let echoed = "Schema: {\"type\": \"object\", \"properties\": {}} and no report";
        assert!(json_report(echoed).is_none(), "an echoed schema is not a report");
    }

    #[test]
    fn prompts_carry_rules_task_and_schema() {
        let schema = serde_json::json!({"type": "object"});
        let text = compose_prompt("Never commit.", "Fix PROJ-1.", Some(&schema));
        let (rules, task, report) = (
            text.find("Never commit.").unwrap(),
            text.find("Fix PROJ-1.").unwrap(),
            text.find("```json fenced block").unwrap(),
        );
        assert!(rules < task && task < report);
        assert_eq!(compose_prompt("", "Fix.", None), "Fix.");
    }

    #[test]
    fn costs_are_estimated_from_prices() {
        let p = Pricing {
            input_per_mtok: 2.0,
            output_per_mtok: 10.0,
        };
        let usage = TokenUsage {
            prompt_tokens: 500_000,
            completion_tokens: 100_000,
        };
        assert_eq!(p.estimate(&usage), Usd::from_dollars(2.0));
        assert_eq!(cost_cap(5.0, Usd::ZERO), Usd::from_dollars(5.0));
        assert_eq!(cost_cap(5.0, Usd::from_dollars(1.0)), Usd::from_dollars(1.0));
    }

    #[test]
    fn policy_patterns_are_escaped() {
        assert_eq!(
            re2_escape("npm run test:unit -- --ci"),
            r"npm run test:unit \-\- \-\-ci"
        );
        assert_eq!(re2_escape("a.b(c)"), r"a\.b\(c\)");
    }
}
