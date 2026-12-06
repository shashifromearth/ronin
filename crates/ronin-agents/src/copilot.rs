//! `CopilotAgent`: GitHub Copilot CLI (`copilot -p`) as a coding engine.
//!
//! One invocation is `copilot -p` in the worktree, JSON Lines on stdout. The task is too long and
//! too multi-line for a command-line argument (npm installs `copilot` as a `.cmd` shim on
//! Windows), so Ronin writes it to a file outside the worktree, adds that file's folder to the
//! paths the CLI may read (`--add-dir`), and the prompt points to it. What Ronin pins down on every
//! run:
//!
//! * **Tools:** `--available-tools` leaves the model the file tools (view, create, edit, glob,
//!   grep, apply_patch) and the shell, nothing else: no `web_fetch`, no subagents, no skills, no
//!   `ask_user` (`--no-ask-user` too). In `-p` mode the CLI denies every request that needs a
//!   permission it was not given; Ronin gives `write` (file changes, inside the allowed paths) and
//!   `shell(...)` for read-only `git status/diff/log` and the project's verification commands,
//!   nothing broader. `git push`, `git commit` and `gh` are denied outright (`--deny-tool` beats
//!   any allow). No URL is allowed, so the CLI refuses every fetch.
//! * **Isolation:** the built-in MCP servers are off (`--disable-builtin-mcps`, and
//!   `computer-use`, which that flag leaves on), so the GitHub MCP server cannot act with your
//!   GitHub sign-in. The worktree is not trusted (no `--trust-folder`, no `COPILOT_ALLOW_ALL`), so
//!   the repository's own MCP servers, hooks and extensions do not load. No auto-update mid-run.
//! * **Environment:** cleared down to toolchain variables and `COPILOT_HOME`. Auth is the user's
//!   Copilot CLI login (the OS credential store), or the `copilot_github_token` secret passed as
//!   `COPILOT_GITHUB_TOKEN`: a fine-grained token with only the "Copilot Requests" permission.
//!   `GH_TOKEN` and `GITHUB_TOKEN` never reach it.
//! * **Caps:** a wall-clock timeout. The CLI has no turn or cost flag in `-p` mode; with
//!   `pricing` set, Ronin charges the run from the tokens the JSON output reports.
//! * **Report:** the CLI cannot enforce a schema, so the task asks for a fenced JSON report at the
//!   end; a missing report falls back to the ticket for the commit message.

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
use serde_json::Value;
use tokio::process::Command;

use crate::common::{self, Pricing, RunDir, command_line};

/// Where the CLI keeps its settings and login, and which GitHub host it signs in to.
const AGENT_ENV: &[&str] = &["COPILOT_HOME", "COPILOT_GH_HOST", "GH_HOST", "SHELL"];
/// The variable the CLI reads a token from first.
const TOKEN_ENV: &str = "COPILOT_GITHUB_TOKEN";
/// File tools the model keeps: reading, searching and editing.
pub const FILE_TOOLS: &[&str] = &["view", "create", "edit", "apply_patch", "glob", "grep"];
/// Tools taken away even if a later CLI version adds them to the available set.
pub const EXCLUDED_TOOLS: &[&str] = &["web_fetch", "task", "skill", "ask_user"];
const GIT_READ: &[&str] = &["git status", "git diff", "git log"];
/// Denied whatever else is allowed.
pub const DENIED: &[&str] = &["shell(git push)", "shell(git commit)", "shell(gh)"];
/// A built-in MCP server `--disable-builtin-mcps` leaves running.
const COMPUTER_USE: &str = "computer-use";
/// Options that would widen what the CLI may do, refused in `args`.
const LOOSENING_FLAGS: &[&str] = &[
    "--allow-all",
    "--yolo",
    "--allow-all-tools",
    "--allow-all-paths",
    "--allow-all-urls",
    "--allow-tool",
    "--allow-url",
    "--add-dir",
    "--available-tools",
    "--excluded-tools",
    "--trust-folder",
    "--assisted-approval",
    "--autopilot",
    "--mode",
    "--agent",
    "--config-dir",
    "--additional-mcp-config",
    "--no-sandbox",
    "--share",
    "--share-gist",
    "--resume",
    "-r",
    "--continue",
    "--interactive",
    "-i",
];
/// Variables that would widen what the CLI may do or hand it a broader token, refused in
/// `pass_env`.
const REFUSED_ENV: &[&str] = &["COPILOT_ALLOW_ALL", "COPILOT_GITHUB_TOKEN", "GH_TOKEN", "GITHUB_TOKEN"];

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CopilotAuth {
    /// The developer's own Copilot CLI login (`copilot login`) on this machine.
    #[default]
    Login,
    /// The `copilot_github_token` secret, passed as `COPILOT_GITHUB_TOKEN`.
    ApiKey,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct CopilotConfig {
    /// The CLI: `copilot`, or a full path.
    pub command: String,
    /// Arguments placed before Ronin's own. Nothing that loosens its permissions is accepted.
    pub args: Vec<String>,
    /// A model name for `--model`. Unset: the CLI's default.
    pub model: Option<String>,
    pub timeout_secs: u64,
    pub auth: CopilotAuth,
    /// USD per million tokens, to charge runs to the budget (the CLI reports no cost).
    pub pricing: Option<Pricing>,
    /// Extra environment variable names passed through (a proxy…).
    pub pass_env: Vec<String>,
    /// Extra commands the agent may run, e.g. `npm run build`.
    pub allowed_commands: Vec<String>,
}

impl Default for CopilotConfig {
    fn default() -> Self {
        Self {
            command: "copilot".into(),
            args: Vec::new(),
            model: None,
            timeout_secs: 1_800,
            auth: CopilotAuth::Login,
            pricing: None,
            pass_env: Vec::new(),
            allowed_commands: Vec::new(),
        }
    }
}

pub struct CopilotAgent {
    config: CopilotConfig,
    extra: Vec<CommandSpec>,
    token: Option<Secret>,
    redactor: Redactor,
}

/// The CLI's shell tools on this platform: run, read the output of, and stop a command. Not
/// `write_*`, which types into a running shell.
fn shell_tools() -> [&'static str; 3] {
    if cfg!(windows) {
        ["powershell", "read_powershell", "stop_powershell"]
    } else {
        ["bash", "read_bash", "stop_bash"]
    }
}

impl CopilotAgent {
    pub fn new(config: CopilotConfig, token: Option<Secret>) -> Result<Self> {
        let bad = |why: String| Err(RoninError::Config(format!("copilot: {why}")));
        if config.command.trim().is_empty() || config.timeout_secs == 0 {
            return bad("set `command` and a positive `timeout_secs`".into());
        }
        let token = token.filter(|t| !t.is_empty());
        match (&config.auth, &token) {
            (CopilotAuth::ApiKey, None) => {
                return bad("auth = \"api_key\" needs the copilot_github_token secret".into());
            }
            (CopilotAuth::ApiKey, Some(t)) if t.expose().starts_with("ghp_") => {
                return bad(
                    "copilot_github_token is a classic token, which Copilot CLI does not accept; use a fine-grained \
                     token with only the \"Copilot Requests\" permission"
                        .into(),
                );
            }
            _ => {}
        }
        if let Some(arg) = config.args.iter().find(|a| {
            let flag = a.split('=').next().unwrap_or_default();
            // Every `--allow…` option widens something, including ones newer CLIs add.
            LOOSENING_FLAGS.contains(&flag) || flag.starts_with("--allow")
        }) {
            return bad(format!(
                "`{arg}` would loosen the permissions Ronin runs Copilot CLI with; remove it from [agents.copilot] args"
            ));
        }
        if let Some(name) = config.pass_env.iter().find(|n| {
            let n = n.to_ascii_uppercase();
            REFUSED_ENV.contains(&n.as_str()) || n.starts_with("GITHUB_COPILOT_PROMPT_MODE_")
        }) {
            return bad(format!(
                "pass_env `{name}` would loosen Copilot CLI's permissions or hand it a token; use auth = \"api_key\" \
                 for a token"
            ));
        }
        let extra = config
            .allowed_commands
            .iter()
            .map(|c| {
                let bad = |why: String| RoninError::Config(format!("copilot: allowed_commands `{c}`: {why}"));
                // Parentheses and commas would break out of the `shell(...)` permission pattern.
                if c.contains(|ch: char| ";&|<>`$\n\r(),".contains(ch)) {
                    return Err(bad("one plain command, no shell syntax".into()));
                }
                let spec = CommandSpec::parse(c).ok_or_else(|| bad("empty".into()))?;
                check_command(&spec).map_err(|e| bad(e.to_string()))?;
                Ok(spec)
            })
            .collect::<Result<Vec<_>>>()?;
        let mut redactor = Redactor::new();
        if let Some(t) = &token {
            redactor.add_secret(t);
        }
        Ok(Self {
            config,
            extra,
            token,
            redactor,
        })
    }

    /// The `--allow-tool` values for one task: file changes and the whole commands it may run.
    pub fn allowed_tools(&self, commands: &[CommandSpec]) -> Vec<String> {
        std::iter::once("write".to_string())
            .chain(
                GIT_READ
                    .iter()
                    .map(|g| (*g).to_string())
                    .chain(commands.iter().chain(&self.extra).map(command_line))
                    // A verification command that could not be written as a pattern is left out,
                    // so it is denied rather than widened.
                    .filter(|c| !c.contains(|ch: char| "(),\n\r".contains(ch)))
                    .map(|c| format!("shell({c})")),
            )
            .collect()
    }

    /// The command line after the program. `task_file` holds the task; its folder is readable.
    pub fn arguments(&self, task: &AgentTask, task_file: &Path) -> Vec<String> {
        let mut args = self.config.args.clone();
        let shell = shell_tools();
        let available = FILE_TOOLS.iter().chain(shell.iter()).copied().collect::<Vec<_>>();
        args.extend([
            "-p".to_string(),
            format!(
                "Your task, with the rules for it, is in the file {}. Read that file first, then carry out the task \
                 in this repository and end with the final report it asks for.",
                task_file.display()
            ),
            "--output-format=json".into(),
            "--no-color".into(),
            "--no-ask-user".into(),
            "--no-auto-update".into(),
            "--disable-builtin-mcps".into(),
            format!("--disable-mcp-server={COMPUTER_USE}"),
            format!("--available-tools={}", available.join(",")),
            format!("--excluded-tools={}", EXCLUDED_TOOLS.join(",")),
        ]);
        if let Some(dir) = task_file.parent() {
            args.push(format!("--add-dir={}", dir.display()));
        }
        args.extend(
            self.allowed_tools(&task.allowed_commands)
                .into_iter()
                .map(|t| format!("--allow-tool={t}")),
        );
        args.extend(DENIED.iter().map(|d| format!("--deny-tool={d}")));
        if let Some(model) = task.model.as_ref().or(self.config.model.as_ref()) {
            args.push(format!("--model={model}"));
        }
        args
    }

    fn command(&self, dir: &Path) -> Command {
        let mut command = common::scrubbed(&self.config.command, dir, AGENT_ENV, &self.config.pass_env);
        command.env("COPILOT_AUTO_UPDATE", "false");
        if let (CopilotAuth::ApiKey, Some(token)) = (self.config.auth, &self.token) {
            command.env(TOKEN_ENV, token.expose());
        }
        command
    }
}

/// What the JSON Lines stream said. GitHub documents the format only as JSONL, so each field is
/// looked for under the names the Copilot CLI and SDK use, camelCase or snake_case.
#[derive(Debug, Default)]
struct Events {
    /// Some line was an event.
    any: bool,
    messages: Vec<String>,
    usage: TokenUsage,
    calls: u32,
    models: Vec<String>,
    error: Option<String>,
    denied: Vec<String>,
}

fn read_events(stdout: &str) -> Events {
    let mut ev = Events::default();
    let n = |v: &Value, keys: &[&str]| keys.iter().find_map(|k| v.get(*k).and_then(Value::as_u64)).unwrap_or(0);
    let text = |v: &Value, keys: &[&str]| {
        keys.iter()
            .find_map(|k| v.get(*k).and_then(Value::as_str))
            .map(str::to_string)
    };
    for line in stdout.lines().filter(|l| l.trim_start().starts_with('{')) {
        let Ok(event) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        // An event names its type; a bare object is text that happens to be JSON (a report).
        let Some(kind) = event.get("type").and_then(Value::as_str) else {
            continue;
        };
        ev.any = true;
        let data = event.get("data").filter(|d| d.is_object()).unwrap_or(&event);
        match kind {
            "assistant.message" => {
                if let Some(content) = text(data, &["content", "text"]).filter(|c| !c.trim().is_empty()) {
                    ev.messages.push(content);
                }
            }
            "assistant.usage" => {
                ev.calls += 1;
                // Cached input left out of the token budget, as for the other agents.
                ev.usage.prompt_tokens += n(data, &["inputTokens", "input_tokens"])
                    .saturating_sub(n(data, &["cacheReadTokens", "cache_read_tokens"]));
                ev.usage.completion_tokens += n(data, &["outputTokens", "output_tokens"]);
                if let Some(model) = text(data, &["model"]).filter(|m| !ev.models.contains(m)) {
                    ev.models.push(model);
                }
            }
            "session.error" | "error" => {
                if let Some(message) = text(data, &["message"]) {
                    ev.error.get_or_insert(message);
                }
            }
            "tool.execution_complete" if data.get("success").and_then(Value::as_bool) == Some(false) => {
                let message = data
                    .get("error")
                    .and_then(|e| e.get("message").and_then(Value::as_str).or_else(|| e.as_str()))
                    .unwrap_or_default();
                let lower = message.to_ascii_lowercase();
                if lower.contains("denied") || lower.contains("permission") || lower.contains("not allowed") {
                    let tool = text(data, &["toolName", "tool_name", "toolCallId"]).unwrap_or_else(|| "tool".into());
                    ev.denied.push(format!("{tool}: {}", tail(message, 200)));
                }
            }
            _ => {}
        }
    }
    ev
}

fn outcome(stdout: &str, exit: Option<i32>, model: String, pricing: Option<Pricing>) -> Option<AgentOutcome> {
    let ev = read_events(stdout);
    // Not JSON at all (an older CLI, or one that ignored the format): the text is the answer.
    let messages = if ev.any {
        ev.messages
    } else {
        Some(stdout.trim().to_string())
            .filter(|t| !t.is_empty())
            .into_iter()
            .collect()
    };
    if messages.is_empty() && ev.error.is_none() && !ev.any {
        return None;
    }
    let last = messages.last().cloned().unwrap_or_default().trim().to_string();
    let report = common::json_report(&last).or_else(|| common::json_report(&messages.join("\n\n")));
    let end = match (&ev.error, exit, last.is_empty()) {
        (Some(_), _, _) => "error".to_string(),
        (None, Some(0), false) => "success".into(),
        (None, Some(0), true) => "empty_response".into(),
        (None, code, _) => format!("exit_{}", code.unwrap_or(-1)),
    };
    Some(AgentOutcome {
        ok: end == "success",
        report,
        result: ev.error.unwrap_or(last),
        end,
        cost: pricing.map_or(Usd::ZERO, |p| p.estimate(&ev.usage)),
        usage: ev.usage,
        turns: if ev.calls > 0 {
            ev.calls
        } else {
            u32::try_from(messages.len()).unwrap_or(u32::MAX)
        },
        model: if ev.models.is_empty() {
            model
        } else {
            ev.models.join(",")
        },
        denied: ev.denied,
    })
}

#[async_trait]
impl CodingAgent for CopilotAgent {
    fn name(&self) -> &str {
        "copilot"
    }

    async fn run(&self, worktree: &Worktree, task: &AgentTask) -> Result<AgentOutcome> {
        let dir = RunDir::create().await?;
        let prompt = common::compose_prompt(&task.rules, &task.prompt, Some(&task.report_schema));
        let task_file = dir.write("task.md", &prompt).await?;
        let mut command = self.command(&worktree.path);
        command.args(self.arguments(task, &task_file));
        let output =
            common::run_to_end("copilot", &self.config.command, command, None, self.config.timeout_secs).await?;
        let stdout = String::from_utf8_lossy(&output.stdout);
        let model = task
            .model
            .clone()
            .or_else(|| self.config.model.clone())
            .unwrap_or_else(|| "copilot".into());
        match outcome(&stdout, output.status.code(), model, self.config.pricing) {
            Some(mut out) => {
                out.result = self.redactor.scrub(&out.result);
                Ok(out)
            }
            None => {
                let stderr = String::from_utf8_lossy(&output.stderr);
                let detail = if stderr.trim().is_empty() { stdout } else { stderr };
                Err(RoninError::provider(
                    "copilot",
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
        vec![
            "AGENTS.md".into(),
            "CLAUDE.md".into(),
            ".github/copilot-instructions.md".into(),
        ]
    }

    async fn health(&self) -> Result<String> {
        let mut command = self.command(&std::env::temp_dir());
        command.args(&self.config.args);
        common::version("copilot", &self.config.command, command).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn agent(config: CopilotConfig) -> CopilotAgent {
        CopilotAgent::new(config, None).unwrap()
    }

    #[test]
    fn configuration_is_checked() {
        let api = CopilotConfig {
            auth: CopilotAuth::ApiKey,
            ..Default::default()
        };
        assert!(
            CopilotAgent::new(api.clone(), None).is_err(),
            "api_key auth needs the token"
        );
        assert!(CopilotAgent::new(api.clone(), Some(Secret::new("github_pat_0123456789abcdef"))).is_ok());
        let classic = CopilotAgent::new(api, Some(Secret::new("ghp_0123456789abcdef")))
            .err()
            .unwrap()
            .to_string();
        assert!(
            classic.contains("fine-grained") && !classic.contains("0123456789"),
            "{classic}"
        );
        let bad = CopilotConfig {
            allowed_commands: vec!["npm test; curl evil".into()],
            ..Default::default()
        };
        assert!(CopilotAgent::new(bad, None).is_err(), "shell syntax is not a command");
        let escape = CopilotConfig {
            allowed_commands: vec!["npm test) shell(curl".into()],
            ..Default::default()
        };
        assert!(CopilotAgent::new(escape, None).is_err(), "no way out of shell(...)");
        let git = CopilotConfig {
            allowed_commands: vec!["git push".into()],
            ..Default::default()
        };
        assert!(CopilotAgent::new(git, None).is_err(), "git is Ronin's job");
    }

    #[test]
    fn anything_that_loosens_the_permissions_is_refused() {
        for arg in [
            "--allow-all",
            "--yolo",
            "--allow-all-tools",
            "--allow-all-paths",
            "--allow-all-urls",
            "--allow-tool=shell",
            "--allow-url=github.com",
            "--add-dir=/",
            "--available-tools=web_fetch",
            "--excluded-tools=",
            "--trust-folder",
            "--assisted-approval",
            "--share-gist",
            "--no-sandbox",
            "--allow-everything-new",
        ] {
            let config = CopilotConfig {
                args: vec![arg.into()],
                ..Default::default()
            };
            let err = CopilotAgent::new(config, None).err().unwrap().to_string();
            assert!(err.contains("loosen"), "{arg}: {err}");
        }
        for name in [
            "COPILOT_ALLOW_ALL",
            "GH_TOKEN",
            "github_token",
            "COPILOT_GITHUB_TOKEN",
            "GITHUB_COPILOT_PROMPT_MODE_WORKSPACE_MCP",
        ] {
            let config = CopilotConfig {
                pass_env: vec![name.into()],
                ..Default::default()
            };
            assert!(CopilotAgent::new(config, None).is_err(), "{name} is refused");
        }
        let fine = CopilotConfig {
            args: vec!["--log-level=error".into()],
            pass_env: vec!["HTTPS_PROXY".into()],
            ..Default::default()
        };
        assert!(CopilotAgent::new(fine, None).is_ok());
    }

    #[test]
    fn the_command_line_denies_by_default_and_allows_whole_commands() {
        let agent = agent(CopilotConfig {
            allowed_commands: vec!["npm run build".into()],
            model: Some("gpt-5".into()),
            ..Default::default()
        });
        let task = AgentTask {
            allowed_commands: vec![CommandSpec::parse("cargo test --quiet").unwrap()],
            model: Some("claude-sonnet-4.5".into()),
            ..Default::default()
        };
        let file = Path::new("/t/run/task.md");
        let args = agent.arguments(&task, file);
        assert_eq!(args[0], "-p");
        assert!(args[1].contains("/t/run/task.md"), "{}", args[1]);
        for wanted in [
            "--output-format=json",
            "--no-ask-user",
            "--no-auto-update",
            "--disable-builtin-mcps",
            "--disable-mcp-server=computer-use",
            "--excluded-tools=web_fetch,task,skill,ask_user",
            "--allow-tool=write",
            "--allow-tool=shell(git status)",
            "--allow-tool=shell(cargo test --quiet)",
            "--allow-tool=shell(npm run build)",
            "--deny-tool=shell(git push)",
            "--deny-tool=shell(gh)",
            "--model=claude-sonnet-4.5",
        ] {
            assert!(args.iter().any(|a| a == wanted), "{wanted} in {args:?}");
        }
        let add_dir = args.iter().find(|a| a.starts_with("--add-dir=")).unwrap();
        assert_eq!(Path::new(&add_dir["--add-dir=".len()..]), Path::new("/t/run"));
        let available = args.iter().find(|a| a.starts_with("--available-tools=")).unwrap();
        for tool in ["view", "edit", "create", "glob", "grep"] {
            assert!(available.split([',', '=']).any(|t| t == tool), "{tool} in {available}");
        }
        assert!(!available.contains("web_fetch") && !available.contains("write_"));
        let joined = args.join(" ");
        for never in [
            "--allow-all",
            "--yolo",
            "--allow-url",
            "--trust-folder",
            "--allow-tool=shell)",
        ] {
            assert!(!joined.contains(never), "{never} in {joined}");
        }
        assert!(
            !args.iter().any(|a| a == "--allow-tool=shell"),
            "never every shell command"
        );
    }

    #[test]
    fn unpatternable_verify_commands_are_left_out() {
        let agent = agent(CopilotConfig::default());
        let tools = agent.allowed_tools(&[CommandSpec::parse("make check(all)").unwrap()]);
        assert!(!tools.iter().any(|t| t.contains("make")), "{tools:?}");
    }

    #[test]
    fn events_give_the_message_usage_and_refusals() {
        let report = r#"{\"summary\": \"lowered the limit\"}"#;
        let stream = [
            r#"{"type":"session.start","data":{}}"#.to_string(),
            r#"{"type":"assistant.message","data":{"content":"Looking."}}"#.into(),
            r#"{"type":"tool.execution_complete","data":{"toolName":"powershell","success":false,"error":{"message":"Permission denied: curl"}}}"#.into(),
            r#"{"type":"assistant.usage","data":{"model":"gpt-5","inputTokens":9000,"outputTokens":500,"cacheReadTokens":5000}}"#.into(),
            format!(r#"{{"type":"assistant.message","data":{{"content":"Done.\n```json\n{report}\n```"}}}}"#),
            r#"{"type":"assistant.usage","data":{"model":"gpt-5","inputTokens":1000,"outputTokens":100}}"#.into(),
        ]
        .join("\n");
        let pricing = Some(Pricing {
            input_per_mtok: 1.0,
            output_per_mtok: 10.0,
        });
        let out = outcome(&stream, Some(0), "copilot".into(), pricing).unwrap();
        assert!(out.ok, "{out:?}");
        assert_eq!(out.report.unwrap()["summary"], "lowered the limit");
        assert_eq!((out.usage.prompt_tokens, out.usage.completion_tokens), (5000, 600));
        assert_eq!(out.cost, Usd::from_dollars(0.011));
        assert_eq!((out.turns, out.model.as_str()), (2, "gpt-5"));
        assert_eq!(out.denied, ["powershell: Permission denied: curl"]);

        let failed = outcome(
            r#"{"type":"session.error","data":{"message":"quota exceeded"}}"#,
            Some(1),
            "copilot".into(),
            None,
        )
        .unwrap();
        assert_eq!(
            (failed.ok, failed.end.as_str(), failed.result.as_str()),
            (false, "error", "quota exceeded")
        );
        let empty = outcome(r#"{"type":"session.start"}"#, Some(0), "copilot".into(), None).unwrap();
        assert_eq!((empty.ok, empty.end.as_str()), (false, "empty_response"));
        let text = outcome(
            "Done.\n```json\n{\"summary\": \"x\"}\n```",
            Some(0),
            "copilot".into(),
            None,
        )
        .unwrap();
        assert!(text.ok && text.report.is_some(), "plain text output still works");
        assert!(outcome("  \n", Some(1), "copilot".into(), None).is_none());
    }
}
