//! `ClaudeCodeAgent` against a fake CLI (`tests/fake_claude.py`). Skipped where Python is missing.

use std::path::{Path, PathBuf};

use ronin_agents::{ClaudeAuth, ClaudeCodeAgent, ClaudeCodeConfig, SandboxMode};
use ronin_core::budget::Usd;
use ronin_core::repo::{RepoRef, ScmKind};
use ronin_core::secret::Secret;
use ronin_core::traits::agent::{AgentTask, CodingAgent};
use ronin_core::traits::scm::Worktree;
use ronin_core::traits::workspace::CommandSpec;
use serde_json::{Value, json};

fn python() -> Option<String> {
    ["python3", "python"].into_iter().map(String::from).find(|p| {
        std::process::Command::new(p)
            .arg("--version")
            .output()
            .is_ok_and(|o| o.status.success())
    })
}

fn fake() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests")
        .join("fake_claude.py")
}

fn agent(python: &str, auth: ClaudeAuth, key: Option<&str>) -> ClaudeCodeAgent {
    let config = ClaudeCodeConfig {
        command: python.into(),
        args: vec![fake().display().to_string()],
        auth,
        sandbox: SandboxMode::Off,
        timeout_secs: 60,
        ..Default::default()
    };
    ClaudeCodeAgent::new(config, key.map(Secret::new)).unwrap()
}

/// A throwaway directory, removed when dropped.
struct Scratch(PathBuf);

impl Scratch {
    fn new() -> Self {
        let dir = std::env::temp_dir().join(format!("ronin-agents-test-{}", uuid::Uuid::now_v7()));
        std::fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }
    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn worktree(dir: &Path) -> Worktree {
    Worktree {
        repo: RepoRef::new(ScmKind::GitHub, "acme", "app"),
        path: dir.to_path_buf(),
        branch: "ronin/t".into(),
        base: "main".into(),
        task_key: "T-1".into(),
    }
}

fn task(prompt: &str) -> AgentTask {
    AgentTask {
        prompt: prompt.into(),
        rules: "Never commit.".into(),
        report_schema: json!({"type": "object", "properties": {"summary": {"type": "string"}}}),
        allowed_commands: vec![CommandSpec::parse("cargo test").unwrap()],
        max_turns: 10,
        max_cost: Usd::from_dollars(2.0),
        model: Some("sonnet".into()),
    }
}

fn seen(dir: &Path) -> Value {
    serde_json::from_str(&std::fs::read_to_string(dir.join(".agent_seen.json")).unwrap()).unwrap()
}

fn after<'a>(args: &'a [Value], flag: &str) -> &'a str {
    let i = args
        .iter()
        .position(|a| a == flag)
        .unwrap_or_else(|| panic!("{flag} in {args:?}"));
    args[i + 1].as_str().unwrap()
}

#[tokio::test]
async fn a_successful_run_reports_cost_turns_refusals_and_the_report() {
    let Some(py) = python() else { return };
    let dir = Scratch::new();
    let out = agent(&py, ClaudeAuth::Login, None)
        .run(&worktree(dir.path()), &task("Add a greeting file."))
        .await
        .unwrap();
    assert!(out.ok, "{out:?}");
    assert_eq!((out.turns, out.cost), (4, Usd::from_dollars(0.12)));
    assert_eq!(out.model, "claude-opus-5-5");
    assert_eq!(out.report.unwrap()["commit"]["subject"], "add hello");
    assert_eq!(out.denied.len(), 1);
    assert!(dir.path().join("hello.txt").exists(), "ran in the worktree");

    let seen = seen(dir.path());
    assert_eq!(seen["prompt"], "Add a greeting file.", "the task goes on stdin");
    let args = seen["args"].as_array().unwrap();
    assert_eq!(after(args, "--permission-mode"), "dontAsk");
    assert_eq!(after(args, "--max-turns"), "10");
    assert_eq!(after(args, "--max-budget-usd"), "2.00");
    assert_eq!(after(args, "--model"), "sonnet");
    assert_eq!(after(args, "--setting-sources"), "project,local");
    assert!(args.iter().any(|a| a == "Bash(cargo test *)"));
    assert!(args.iter().any(|a| a == "WebFetch"));
    assert!(args.iter().any(|a| a == "--strict-mcp-config"));
    let rules = after(args, "--append-system-prompt-file");
    assert!(!Path::new(rules).exists(), "temporary files are cleaned up");
    assert!(
        !rules.starts_with(&*dir.path().to_string_lossy()),
        "and never in the worktree"
    );

    let env: Vec<&str> = seen["env"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(Value::as_str)
        .collect();
    assert!(env.iter().any(|e| e.eq_ignore_ascii_case("PATH")));
    assert!(env.contains(&"DISABLE_AUTOUPDATER"));
    for leaked in ["CARGO_MANIFEST_DIR", "CARGO_PKG_NAME", "ANTHROPIC_API_KEY"] {
        assert!(!env.contains(&leaked), "{leaked} must not reach the agent");
    }
}

#[tokio::test]
async fn api_key_auth_passes_the_key_and_errors_never_show_it() {
    let Some(py) = python() else { return };
    let dir = Scratch::new();
    let agent = agent(&py, ClaudeAuth::ApiKey, Some("sk-ant-test-0123456789abcdef"));
    let err = agent
        .run(&worktree(dir.path()), &task("SCENARIO=garbage"))
        .await
        .unwrap_err()
        .to_string();
    assert_eq!(seen(dir.path())["api_key"], "sk-ant-test-0123456789abcdef");
    assert!(err.contains("no result") && err.contains("fatal"), "{err}");
    assert!(!err.contains("0123456789abcdef"), "{err}");
}

#[tokio::test]
async fn a_capped_run_is_an_unsuccessful_outcome_not_an_error() {
    let Some(py) = python() else { return };
    let dir = Scratch::new();
    let out = agent(&py, ClaudeAuth::Login, None)
        .run(&worktree(dir.path()), &task("SCENARIO=max_turns"))
        .await
        .unwrap();
    assert!(!out.ok);
    assert_eq!(out.end, "error_max_turns");
    assert_eq!(out.result, "reached the turn limit");
}

#[tokio::test]
async fn health_reports_the_version_and_a_missing_cli_is_a_config_error() {
    let Some(py) = python() else { return };
    assert_eq!(
        agent(&py, ClaudeAuth::Login, None).health().await.unwrap(),
        "9.9.9 (Claude Code)"
    );
    let missing = ClaudeCodeAgent::new(
        ClaudeCodeConfig {
            command: "definitely-not-a-claude-binary".into(),
            ..Default::default()
        },
        None,
    )
    .unwrap();
    let err = missing.health().await.unwrap_err().to_string();
    assert!(err.contains("install Claude Code"), "{err}");
}
