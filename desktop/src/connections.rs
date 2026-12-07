//! Settings → Connections and the first-launch Setup screen.
//!
//! Everything goes through the `ronin` CLI, so the desktop app never edits `config.toml` or the
//! keyring itself: `ronin --json status` and `ronin --json setup --detect` read, `ronin secrets
//! set` (value on stdin), `ronin enable` / `ronin disable` and `ronin setup --yes` change. Secret
//! values pass from the window to Ronin's stdin and are never kept, logged or shown.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::engine;

/// The secrets the window may set, and what each is for.
pub const SECRETS: &[(&str, &str)] = &[
    ("github_token", "GitHub token"),
    ("jira_token", "Jira API token"),
    ("azure_devops_pat", "Azure DevOps personal access token"),
    ("linear_api_key", "Linear API key"),
    ("slack_bot_token", "Slack bot token"),
    ("anthropic_api_key", "Claude (Anthropic) API key"),
    ("openai_api_key", "OpenAI API key"),
];

/// Parts the window may switch. Not `mcp`: that changes Claude Code's own settings, which is a
/// terminal decision (`ronin enable mcp`).
const PARTS: &[(&str, &str, &str)] = &[
    (
        "prs",
        "Open draft pull requests on GitHub",
        "Ronin's work reaches the reviewer as a draft PR.",
    ),
    (
        "triggers",
        "Start work from GitHub labels and comments",
        "A `ronin:fix` label or a `/ronin fix` comment queues a task while Ronin runs.",
    ),
    (
        "slack",
        "Draft status updates to Slack",
        "Updates are drafts until someone approves them.",
    ),
    (
        "gh-login",
        "Use the GitHub CLI's sign-in",
        "No separate GitHub token needed.",
    ),
    (
        "az-login",
        "Use the Azure CLI's sign-in",
        "No separate Azure DevOps token needed.",
    ),
    (
        "claude-code",
        "Claude Code writes the code",
        "One coding agent at a time.",
    ),
    ("codex", "Codex writes the code", "One coding agent at a time."),
    ("gemini", "Gemini CLI writes the code", "One coding agent at a time."),
    ("copilot", "Copilot writes the code", "One coding agent at a time."),
];

// ---- what the CLI prints -----------------------------------------------------------------------

#[derive(Debug, Clone, Deserialize)]
struct Setting {
    name: String,
    value: String,
}

#[derive(Debug, Clone, Deserialize)]
struct PartState {
    part: String,
    on: Option<bool>,
    detail: String,
}

#[derive(Debug, Clone, Deserialize)]
pub struct Status {
    config: Option<PathBuf>,
    settings: Vec<Setting>,
    parts: Vec<PartState>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize, Serialize)]
pub struct CliState {
    pub installed: bool,
    pub signed_in: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
pub struct Found {
    pub config: Option<PathBuf>,
    #[serde(default)]
    pub github_cli: CliState,
    #[serde(default)]
    pub azure_cli: CliState,
    #[serde(default)]
    pub agents: Vec<String>,
    #[serde(default)]
    pub secrets: BTreeMap<String, String>,
    #[serde(default)]
    pub ollama: Vec<String>,
    pub package_manager: Option<String>,
    #[serde(default)]
    pub claude_app: bool,
    pub os_user: Option<String>,
    pub git_name: Option<String>,
}

pub async fn status(exe: &Path) -> Result<Status, String> {
    let out = engine::cli(exe, &["--json", "status"], None, Duration::from_secs(60)).await?;
    serde_json::from_str(&out).map_err(|e| format!("Ronin's status wasn't readable ({e})"))
}

pub async fn detect(exe: &Path) -> Result<Found, String> {
    let out = engine::cli(exe, &["--json", "setup", "--detect"], None, Duration::from_secs(90))
        .await
        .map_err(|e| {
            if e.contains("--detect") || e.contains("unexpected argument") {
                "This copy of Ronin is too old for this screen. Update Ronin.".to_string()
            } else {
                e
            }
        })?;
    serde_json::from_str(&out).map_err(|e| format!("Ronin's findings weren't readable ({e})"))
}

// ---- the Settings screen -----------------------------------------------------------------------

#[derive(Debug, Clone, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct Account {
    pub id: &'static str,
    pub name: &'static str,
    /// `tickets`, `code`, `messages` or `model`.
    pub group: &'static str,
    pub connected: bool,
    /// How it is connected, or what connecting gives you.
    pub how: String,
    /// `sign_in` (the CLI's browser sign-in), `use_cli` (switch on the CLI's sign-in), `token`.
    pub action: Option<&'static str>,
    /// The secret a `token` action sets.
    pub secret: Option<&'static str>,
    pub secret_label: Option<&'static str>,
}

#[derive(Debug, Clone, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct PartRow {
    pub part: &'static str,
    pub label: &'static str,
    pub help: &'static str,
    /// `None`: doesn't apply on this computer; `detail` says why.
    pub on: Option<bool>,
    pub detail: String,
}

#[derive(Debug, Clone, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct Connections {
    pub config: Option<String>,
    pub accounts: Vec<Account>,
    pub settings: Vec<(String, String)>,
    pub parts: Vec<PartRow>,
    pub agents: Vec<String>,
    pub ollama: Vec<String>,
}

fn where_set(found: &Found, name: &str) -> Option<String> {
    found.secrets.get(name).map(|s| match s.as_str() {
        "OS keyring" => "Saved in Windows Credential Manager".to_string(),
        other => format!("Set in {other}"),
    })
}

fn secret_label(name: &str) -> Option<&'static str> {
    SECRETS.iter().find(|(n, _)| *n == name).map(|(_, l)| *l)
}

fn token(
    id: &'static str,
    name: &'static str,
    group: &'static str,
    secret: &'static str,
    found: &Found,
    unset: &str,
) -> Account {
    let how = where_set(found, secret);
    Account {
        id,
        name,
        group,
        connected: how.is_some(),
        how: how.unwrap_or_else(|| unset.to_string()),
        action: Some("token"),
        secret: Some(secret),
        secret_label: secret_label(secret),
    }
}

pub fn connections(status: &Status, found: &Found) -> Connections {
    let part_on = |p: &str| status.parts.iter().find(|s| s.part == p).and_then(|s| s.on);
    let mut accounts = Vec::new();

    // GitHub: a token, or the GitHub CLI's sign-in when Ronin may use it.
    let gh_token = where_set(found, "github_token");
    let gh_cli = found.github_cli;
    let (connected, how, action) = match (&gh_token, gh_cli.signed_in, part_on("gh-login")) {
        (Some(how), _, _) => (true, how.clone(), Some("token")),
        (None, true, Some(true)) => (true, "Signed in with the GitHub CLI".into(), None),
        (None, true, _) => (
            false,
            "The GitHub CLI is signed in, but Ronin isn't using it yet".into(),
            Some("use_cli"),
        ),
        (None, false, _) if gh_cli.installed => (false, "Not connected".into(), Some("sign_in")),
        (None, false, _) => (false, "Not connected: add a token".into(), Some("token")),
    };
    accounts.push(Account {
        id: "github",
        name: "GitHub",
        group: "code",
        connected,
        how,
        action,
        secret: Some("github_token"),
        secret_label: secret_label("github_token"),
    });
    accounts.push(token(
        "jira",
        "Jira",
        "tickets",
        "jira_token",
        found,
        "Not connected: add an API token",
    ));

    let az_pat = where_set(found, "azure_devops_pat");
    let az = found.azure_cli;
    let (connected, how, action) = match (&az_pat, az.signed_in, part_on("az-login")) {
        (Some(how), _, _) => (true, how.clone(), Some("token")),
        (None, true, Some(true)) => (true, "Signed in with the Azure CLI".into(), None),
        (None, true, Some(false)) => (
            false,
            "The Azure CLI is signed in, but Ronin isn't using it yet".into(),
            Some("use_cli"),
        ),
        (None, _, _) if az.installed => (false, "Not connected".into(), Some("sign_in")),
        (None, _, _) => (
            false,
            "Not connected: add a personal access token".into(),
            Some("token"),
        ),
    };
    accounts.push(Account {
        id: "azure",
        name: "Azure DevOps",
        group: "tickets",
        connected,
        how,
        action,
        secret: Some("azure_devops_pat"),
        secret_label: secret_label("azure_devops_pat"),
    });
    accounts.push(token(
        "linear",
        "Linear",
        "tickets",
        "linear_api_key",
        found,
        "Not connected",
    ));
    accounts.push(token(
        "slack",
        "Slack",
        "messages",
        "slack_bot_token",
        found,
        "Not connected",
    ));
    accounts.push(token(
        "anthropic",
        "Claude (Anthropic)",
        "model",
        "anthropic_api_key",
        found,
        "No key: Ronin uses the model in Settings",
    ));
    accounts.push(token("openai", "OpenAI", "model", "openai_api_key", found, "No key"));

    let parts = PARTS
        .iter()
        .filter_map(|(part, label, help)| {
            let s = status.parts.iter().find(|s| s.part == *part)?;
            Some(PartRow {
                part,
                label,
                help,
                on: s.on,
                detail: s.detail.clone(),
            })
        })
        .collect();
    Connections {
        config: status.config.as_ref().map(|p| p.display().to_string()),
        accounts,
        settings: status
            .settings
            .iter()
            .map(|s| (s.name.clone(), s.value.clone()))
            .collect(),
        parts,
        agents: found.agents.clone(),
        ollama: found.ollama.clone(),
    }
}

// ---- the Setup screen --------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct SetupItem {
    pub name: &'static str,
    pub found: bool,
    pub detail: String,
}

#[derive(Debug, Clone, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct SetupView {
    pub name: Option<String>,
    pub items: Vec<SetupItem>,
    /// Nothing is needed to start: everything missing can be added later in Settings.
    pub later: Vec<&'static str>,
}

fn agent_name(engine: &str) -> &str {
    match engine {
        "claude_code" => "Claude Code",
        "codex" => "Codex",
        "gemini" => "Gemini CLI",
        "copilot" => "Copilot CLI",
        "aider" => "Aider",
        other => other,
    }
}

pub fn setup_view(found: &Found) -> SetupView {
    let has = |s: &str| found.secrets.contains_key(s);
    let github = found.github_cli.signed_in || has("github_token");
    let tickets = has("jira_token") || has("azure_devops_pat") || has("linear_api_key") || found.azure_cli.signed_in;
    let model = has("anthropic_api_key") || has("openai_api_key") || !found.ollama.is_empty();
    let agents: Vec<&str> = found.agents.iter().map(|a| agent_name(a)).collect();
    let items = vec![
        SetupItem {
            name: "GitHub",
            found: github,
            detail: if found.github_cli.signed_in {
                "Signed in with the GitHub CLI".into()
            } else if has("github_token") {
                "A GitHub token is saved".into()
            } else {
                "Not signed in. Ronin can still read local projects.".into()
            },
        },
        SetupItem {
            name: "Jira, Azure DevOps or Linear",
            found: tickets,
            detail: if tickets {
                "A sign-in for your tickets is saved".into()
            } else {
                "None yet. GitHub issues work without one.".into()
            },
        },
        SetupItem {
            name: "A model to think with",
            found: model,
            detail: if has("anthropic_api_key") {
                "Claude (Anthropic key saved)".into()
            } else if has("openai_api_key") {
                "OpenAI (key saved)".into()
            } else if let Some(m) = found.ollama.first() {
                format!("{m}, running on this computer")
            } else {
                "None yet: add a key in Settings later".into()
            },
        },
        SetupItem {
            name: "A coding agent",
            found: !agents.is_empty(),
            detail: if agents.is_empty() {
                "None found. Ronin's built-in engine writes the code.".into()
            } else {
                format!("{} found", agents.join(", "))
            },
        },
    ];
    let later = items.iter().filter(|i| !i.found).map(|i| i.name).collect();
    SetupView {
        name: found.os_user.clone().or_else(|| found.git_name.clone()),
        items,
        later,
    }
}

/// `ronin setup --yes` in Ronin's config folder: takes the proposal, asks nothing. Missing keys
/// are listed by Ronin to set later.
pub async fn run_setup(exe: &Path) -> Result<(), String> {
    let dir = engine::config_dir().ok_or("There's no folder for Ronin's settings on this computer.")?;
    std::fs::create_dir_all(&dir).map_err(|e| format!("couldn't create {} ({e})", dir.display()))?;
    engine::cli(exe, &["setup", "--yes"], None, Duration::from_secs(300))
        .await
        .map(|_| ())
}

// ---- changes -----------------------------------------------------------------------------------

pub async fn set_secret(exe: &Path, name: &str, value: &str) -> Result<(), String> {
    if !SECRETS.iter().any(|(n, _)| *n == name) {
        return Err(format!("{name} can't be set from here."));
    }
    if value.trim().is_empty() {
        return Err("Paste the token first.".into());
    }
    engine::cli(exe, &["secrets", "set", name], Some(value), Duration::from_secs(60))
        .await
        .map(|_| ())
}

pub async fn set_part(exe: &Path, part: &str, on: bool) -> Result<(), String> {
    if !PARTS.iter().any(|(p, _, _)| *p == part) {
        return Err(format!("{part} can't be switched from here."));
    }
    let verb = if on { "enable" } else { "disable" };
    engine::cli(exe, &[verb, part], None, Duration::from_secs(60))
        .await
        .map(|_| ())
}

/// Opens the GitHub or Azure CLI's own browser sign-in in a console window of its own (the
/// GitHub CLI shows a one-time code there). Doesn't wait for it.
pub fn sign_in(which: &str) -> Result<(), String> {
    let (program, args): (&str, &[&str]) = match which {
        "github" => (
            "gh",
            &[
                "auth",
                "login",
                "--web",
                "--hostname",
                "github.com",
                "--git-protocol",
                "https",
            ],
        ),
        "azure" => ("az", &["login"]),
        other => return Err(format!("no sign-in for {other}")),
    };
    let mut cmd = std::process::Command::new(program);
    cmd.args(args);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NEW_CONSOLE: u32 = 0x0000_0010;
        cmd.creation_flags(CREATE_NEW_CONSOLE);
    }
    cmd.spawn()
        .map(|_| ())
        .map_err(|e| format!("couldn't start the {program} sign-in ({e})"))
}

// ---- samples -----------------------------------------------------------------------------------

/// What a typical new computer shows, for the sample Settings and Setup screens.
pub fn sample_found() -> Found {
    Found {
        config: None,
        github_cli: CliState {
            installed: true,
            signed_in: true,
        },
        azure_cli: CliState::default(),
        agents: vec!["copilot".into()],
        secrets: BTreeMap::new(),
        ollama: vec!["qwen2.5:7b".into()],
        package_manager: Some("winget".into()),
        claude_app: false,
        os_user: Some("asha".into()),
        git_name: None,
    }
}

pub fn sample_status() -> Status {
    let setting = |name: &str, value: &str| Setting {
        name: name.into(),
        value: value.into(),
    };
    let part = |part: &str, on: Option<bool>, detail: &str| PartState {
        part: part.into(),
        on,
        detail: detail.into(),
    };
    Status {
        config: None,
        settings: vec![
            setting("Sending", "drafts only: nothing leaves without your approval"),
            setting("Model", "qwen2.5:7b on this computer (local)"),
            setting("Tickets", "GitHub Issues acme/supplier-onboarding-service"),
            setting("Writes code", "Copilot CLI"),
            setting("Cost cap", "$7 per run"),
        ],
        parts: vec![
            part("prs", Some(true), "draft pull requests on GitHub"),
            part("triggers", Some(false), "labels and comments start runs"),
            part("slack", Some(false), "status updates drafted to Slack"),
            part("gh-login", Some(true), "github_token from the GitHub CLI"),
            part("az-login", None, "needs Azure DevOps as a tracker"),
            part("claude-code", None, "Claude Code is not installed"),
            part("copilot", Some(true), "Copilot CLI writes the code"),
        ],
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn status(parts: &[(&str, Option<bool>)]) -> Status {
        Status {
            config: Some(PathBuf::from("config.toml")),
            settings: vec![Setting {
                name: "Model".into(),
                value: "qwen2.5:7b (local)".into(),
            }],
            parts: parts
                .iter()
                .map(|(p, on)| PartState {
                    part: p.to_string(),
                    on: *on,
                    detail: String::new(),
                })
                .collect(),
        }
    }

    #[test]
    fn github_connects_by_token_or_by_the_cli_once_ronin_may_use_it() {
        let mut found = Found {
            github_cli: CliState {
                installed: true,
                signed_in: true,
            },
            ..Found::default()
        };
        let off = connections(&status(&[("gh-login", Some(false))]), &found);
        let gh = &off.accounts[0];
        assert!(!gh.connected);
        assert_eq!(gh.action, Some("use_cli"));

        let on = connections(&status(&[("gh-login", Some(true))]), &found);
        assert!(on.accounts[0].connected);

        found.secrets.insert("github_token".into(), "OS keyring".into());
        let token = connections(&status(&[]), &found);
        assert_eq!(token.accounts[0].how, "Saved in Windows Credential Manager");
    }

    #[test]
    fn the_window_never_switches_claude_codes_own_settings() {
        let c = connections(&status(&[("mcp", Some(false)), ("prs", Some(true))]), &Found::default());
        assert!(c.parts.iter().all(|p| p.part != "mcp"));
        assert!(c.parts.iter().any(|p| p.part == "prs"));
    }

    #[test]
    fn setup_lists_what_was_found_and_what_can_wait() {
        let found: Found = serde_json::from_str(
            r#"{"config":null,"github_cli":{"installed":true,"signed_in":true},"azure_cli":{"installed":false,"signed_in":false},
                "agents":["copilot"],"secrets":{},"ollama":["qwen2.5:7b"],"package_manager":"winget","claude_app":false,
                "os_user":"asha","git_name":null}"#,
        )
        .unwrap();
        let v = setup_view(&found);
        assert_eq!(v.name.as_deref(), Some("asha"));
        assert_eq!(v.later, ["Jira, Azure DevOps or Linear"]);
        assert!(v.items[3].detail.contains("Copilot CLI"));
    }
}
