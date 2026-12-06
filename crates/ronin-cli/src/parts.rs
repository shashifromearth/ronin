//! `ronin status`, `ronin enable` and `ronin disable`: what this install uses, and the optional
//! parts switched on and off without opening the config.
//!
//! `status` only reads: the config, where each key comes from (never the key), and whether Ronin
//! is added to Claude Code. `ronin config check` is the one that tries the connections.
//!
//! `enable` and `disable` edit the config file line by line ([`Doc`]), so its comments and layout
//! stay as they were. Every edit is parsed again and checked before it is written; when the file
//! is laid out in a way the editor does not handle (inline tables, dotted keys), nothing is
//! written and the error says so.

use std::path::{Path, PathBuf};

use clap::ValueEnum;
use ronin_core::policy::SendPolicy;
use ronin_core::{Result, RoninError};
use ronin_trackers::AzureAuth;
use serde::Serialize;

use crate::config::{Config, LlmBackend, Loaded, MemoryBackend, StoreBackend};
use crate::secrets::Secrets;

/// An optional part `ronin enable` and `ronin disable` switch.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum Part {
    /// Draft pull requests on GitHub (`[scm.github]`).
    Prs,
    /// GitHub labels and `/ronin` comments start runs (`[triggers.github]`).
    Triggers,
    /// Status updates drafted to Slack (`[comm.slack]`).
    Slack,
    /// `github_token` from the GitHub CLI's sign-in (`[ronin] github_cli_login`).
    GhLogin,
    /// Azure DevOps through the Azure CLI's sign-in (`[trackers.azure_devops] auth`).
    AzLogin,
    /// Ronin in Claude Code, as an MCP server (`claude mcp add`).
    Mcp,
    /// Claude Code writes the code (`[modes.development] engine`).
    ClaudeCode,
    /// Codex CLI writes the code.
    Codex,
    /// Gemini CLI writes the code.
    Gemini,
    /// GitHub Copilot CLI writes the code.
    Copilot,
    /// Aider writes the code.
    Aider,
}

pub const ALL: [Part; 11] = [
    Part::Prs,
    Part::Triggers,
    Part::Slack,
    Part::GhLogin,
    Part::AzLogin,
    Part::Mcp,
    Part::ClaudeCode,
    Part::Codex,
    Part::Gemini,
    Part::Copilot,
    Part::Aider,
];

impl Part {
    pub fn name(self) -> &'static str {
        match self {
            Self::Prs => "prs",
            Self::Triggers => "triggers",
            Self::Slack => "slack",
            Self::GhLogin => "gh-login",
            Self::AzLogin => "az-login",
            Self::Mcp => "mcp",
            Self::ClaudeCode => "claude-code",
            Self::Codex => "codex",
            Self::Gemini => "gemini",
            Self::Copilot => "copilot",
            Self::Aider => "aider",
        }
    }

    /// The engine name in `[modes.development] engine`, for the coding agents.
    pub fn engine(self) -> Option<&'static str> {
        match self {
            Self::ClaudeCode => Some("claude_code"),
            Self::Codex => Some("codex"),
            Self::Gemini => Some("gemini"),
            Self::Copilot => Some("copilot"),
            Self::Aider => Some("aider"),
            _ => None,
        }
    }

    /// The program on `PATH` an engine runs.
    fn program(self) -> Option<&'static str> {
        match self {
            Self::ClaudeCode | Self::Mcp => Some("claude"),
            Self::Codex => Some("codex"),
            Self::Gemini => Some("gemini"),
            Self::Copilot => Some("copilot"),
            Self::Aider => Some("aider"),
            _ => None,
        }
    }

    fn agent_label(engine: &str) -> &'static str {
        match engine {
            "claude_code" => "Claude Code",
            "codex" => "Codex CLI",
            "gemini" => "Gemini CLI",
            "copilot" => "Copilot CLI",
            "aider" => "Aider",
            _ => "a coding agent",
        }
    }

    /// The secret the part needs once on, if any.
    pub fn secret(self) -> Option<&'static str> {
        match self {
            Self::Prs | Self::Triggers => Some("github_token"),
            Self::Slack => Some("slack_bot_token"),
            _ => None,
        }
    }
}

// ---- status ------------------------------------------------------------------------------------

#[derive(Debug, Serialize)]
pub struct Setting {
    pub name: &'static str,
    pub value: String,
}

#[derive(Debug, Serialize)]
pub struct PartState {
    pub part: Part,
    /// `None`: does not apply here (no Azure DevOps tracker, Claude Code not installed…).
    pub on: Option<bool>,
    pub detail: String,
}

#[derive(Debug, Serialize)]
pub struct Status {
    pub config: Option<PathBuf>,
    pub settings: Vec<Setting>,
    pub parts: Vec<PartState>,
}

/// Where a secret comes from, or how to set it.
async fn key(secrets: &Secrets, name: &str) -> Result<String> {
    Ok(match secrets.lookup(name).await? {
        Some((_, source)) => source.to_string(),
        None => format!("not set: ronin secrets set {name}"),
    })
}

fn is_local(url: &str) -> bool {
    url.contains("://localhost") || url.contains("://127.0.0.1")
}

/// What this install uses. `mcp`: whether Ronin is added to Claude Code (`None`: Claude Code is
/// not installed); `installed`: whether a program is on `PATH`.
pub async fn status(
    loaded: &Loaded,
    secrets: &Secrets,
    mcp: Option<bool>,
    installed: impl Fn(&str) -> bool,
) -> Result<Status> {
    let c = &loaded.config;
    let mut settings = Vec::new();
    let mut set = |name, value: String| settings.push(Setting { name, value });

    set(
        "Sending",
        match c.send.mode {
            SendPolicy::DraftOnly => "drafts only: nothing leaves without your approval".to_string(),
            SendPolicy::AllowList => format!(
                "auto-sends to {} allow-listed target(s); everything else waits for your approval",
                c.send.allow_list.len()
            ),
            SendPolicy::Autonomous => "AUTONOMOUS: drafts are sent without approval".to_string(),
        },
    );

    let model = match c.llm.default_provider() {
        LlmBackend::Anthropic => match &c.llm.anthropic {
            Some(a) => format!("Claude {} (key: {})", a.model, key(secrets, "anthropic_api_key").await?),
            None => "Claude, but [llm.anthropic] is missing".into(),
        },
        LlmBackend::Openai => match &c.llm.openai {
            Some(o) if is_local(&o.base_url) => format!("{} on {} (local)", o.model, o.base_url),
            Some(o) if o.base_url.contains("api.openai.com") => {
                format!("OpenAI {} (key: {})", o.model, key(secrets, "openai_api_key").await?)
            }
            Some(o) => format!(
                "{} on {} (key: {})",
                o.model,
                o.base_url,
                key(secrets, "openai_api_key").await?
            ),
            None => "none: run `ronin setup`".into(),
        },
    };
    set("Model", model);

    let github_key = key(secrets, "github_token").await?;
    let mut tickets = Vec::new();
    if let Some(g) = &c.trackers.github {
        tickets.push(format!("GitHub Issues {} (token: {github_key})", g.repos.join(", ")));
    }
    if let Some(j) = &c.trackers.jira {
        tickets.push(format!(
            "Jira {} (token: {})",
            j.base_url,
            key(secrets, "jira_token").await?
        ));
    }
    if let Some(a) = &c.trackers.azure_devops {
        let how = match a.auth {
            AzureAuth::AzureCli => "Azure CLI sign-in".to_string(),
            AzureAuth::Pat => format!("token: {}", key(secrets, "azure_devops_pat").await?),
        };
        tickets.push(format!("Azure DevOps {}, project {} ({how})", a.org_url, a.project));
    }
    if let Some(l) = &c.trackers.linear {
        let team = l.team.clone().unwrap_or_default();
        tickets.push(format!(
            "Linear {team} (key: {})",
            key(secrets, "linear_api_key").await?
        ));
    }
    set(
        "Tickets",
        if tickets.is_empty() {
            "none: run `ronin setup`".into()
        } else {
            tickets.join("; ")
        },
    );

    let engine = c.modes.development.engine.as_deref().filter(|e| *e != "builtin");
    set(
        "Writes code",
        match engine {
            None => "Ronin's built-in engine, with the model".into(),
            Some("claude_code") => "Claude Code, with your Claude login".into(),
            Some(e) => Part::agent_label(e).into(),
        },
    );
    set(
        "Cost cap",
        match c.budget.max_cost {
            Some(cap) => {
                let dollars = format!("{:.2}", cap.dollars());
                format!("${} per run", dollars.strip_suffix(".00").unwrap_or(&dollars))
            }
            None => "none".into(),
        },
    );
    let memory = match c.memory.backend {
        MemoryBackend::Local => "local",
        MemoryBackend::Qdrant => "Qdrant",
    };
    let store = match c.store.backend {
        StoreBackend::Local => "local",
        StoreBackend::Mongo => "MongoDB",
    };
    set(
        "Data",
        format!("{} (memory: {memory}, state: {store})", loaded.data_dir().display()),
    );

    let mut parts = Vec::new();
    for part in ALL {
        let (on, detail) = match part {
            Part::Prs => (
                Some(c.scm.github.is_some()),
                format!("draft pull requests on GitHub (token: {github_key})"),
            ),
            Part::Triggers if c.trackers.github.is_none() => (None, "needs GitHub Issues as a tracker".into()),
            Part::Triggers => (
                Some(c.triggers.github.is_some()),
                format!(
                    "labels ({}) and `{} <mode>` comments start runs while `ronin serve` runs; allowed: {}",
                    c.triggers.labels.keys().cloned().collect::<Vec<_>>().join(", "),
                    c.triggers.command,
                    c.triggers.allowed_users.join(", ")
                ),
            ),
            Part::Slack => (
                Some(c.comm.slack.is_some()),
                format!(
                    "status updates drafted to Slack (token: {})",
                    key(secrets, "slack_bot_token").await?
                ),
            ),
            Part::GhLogin => (
                Some(c.ronin.github_cli_login),
                "github_token from the GitHub CLI when it is not set elsewhere".into(),
            ),
            Part::AzLogin if c.trackers.azure_devops.is_none() => (None, "needs Azure DevOps as a tracker".into()),
            Part::AzLogin => (
                Some(
                    c.trackers
                        .azure_devops
                        .as_ref()
                        .is_some_and(|a| a.auth == AzureAuth::AzureCli),
                ),
                "Azure DevOps with your `az login` (SSO) instead of a token".into(),
            ),
            Part::Mcp => match mcp {
                None => (None, "Claude Code is not installed".into()),
                Some(on) => (Some(on), "ask for Ronin in Claude Code (MCP server)".into()),
            },
            _ => {
                let name = part.engine().unwrap_or_default();
                let found = part.program().is_some_and(&installed);
                let label = Part::agent_label(name);
                let on = engine == Some(name);
                if !found && !on {
                    (None, format!("{label} is not installed"))
                } else {
                    (Some(on), format!("{label} writes the code (one engine at a time)"))
                }
            }
        };
        parts.push(PartState { part, on, detail });
    }
    Ok(Status {
        config: loaded.path.clone(),
        settings,
        parts,
    })
}

pub fn render_status(s: &Status) -> String {
    let mut text = format!("Ronin {}", env!("CARGO_PKG_VERSION"));
    match &s.config {
        Some(path) => text.push_str(&format!(", config {}\n\n", path.display())),
        None => text.push_str(": no config yet. Run `ronin setup`.\n\n"),
    }
    for setting in &s.settings {
        text.push_str(&format!("  {:<12} {}\n", setting.name, setting.value));
    }
    text.push_str("\nParts (ronin enable <part>, ronin disable <part>):\n");
    for p in &s.parts {
        let state = match p.on {
            Some(true) => "on ",
            Some(false) => "off",
            None => " - ",
        };
        text.push_str(&format!("  {state}  {:<12} {}\n", p.part.name(), p.detail));
    }
    text.push_str("\nModel and trackers: rerun `ronin setup`. Connections: `ronin config check`.\n");
    text
}

// ---- editing the file --------------------------------------------------------------------------

/// A TOML file as lines, edited in place so comments and layout survive.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Doc {
    lines: Vec<String>,
    trailing_newline: bool,
}

impl Doc {
    pub fn parse(text: &str) -> Self {
        Self {
            lines: text.lines().map(str::to_string).collect(),
            trailing_newline: text.ends_with('\n') || text.is_empty(),
        }
    }

    pub fn text(&self) -> String {
        let mut text = self.lines.join("\n");
        if self.trailing_newline {
            text.push('\n');
        }
        text
    }

    /// For each line, whether it starts inside a multi-line string.
    fn in_string(&self) -> Vec<bool> {
        let mut inside: Option<&str> = None;
        self.lines
            .iter()
            .map(|line| {
                let start = inside.is_some();
                let mut rest = line.as_str();
                loop {
                    match inside {
                        Some(delim) => match rest.find(delim) {
                            Some(i) => {
                                rest = &rest[i + 3..];
                                inside = None;
                            }
                            None => break,
                        },
                        None => {
                            let code = rest.split('#').next().unwrap_or("");
                            let next = ["\"\"\"", "'''"]
                                .into_iter()
                                .filter_map(|d| code.find(d).map(|i| (i, d)))
                                .min();
                            match next {
                                Some((i, d)) => {
                                    rest = &rest[i + 3..];
                                    inside = Some(d);
                                }
                                None => break,
                            }
                        }
                    }
                }
                start
            })
            .collect()
    }

    /// The table a header line opens: `a.b` for `[a.b]` (and for `[[a.b]]`).
    fn header(line: &str) -> Option<String> {
        let code = line.split('#').next().unwrap_or("").trim();
        let inner = code.strip_prefix('[')?.strip_suffix(']')?;
        let inner = inner
            .strip_prefix('[')
            .and_then(|i| i.strip_suffix(']'))
            .unwrap_or(inner);
        Some(
            inner
                .split('.')
                .map(|p| p.trim().trim_matches('"'))
                .collect::<Vec<_>>()
                .join("."),
        )
    }

    /// Header indexes, with the table each opens.
    fn headers(&self) -> Vec<(usize, String)> {
        let in_string = self.in_string();
        self.lines
            .iter()
            .enumerate()
            .filter(|(i, _)| !in_string[*i])
            .filter_map(|(i, line)| Self::header(line).map(|name| (i, name)))
            .collect()
    }

    /// `[name]`: its header line and the end (exclusive) of its body.
    fn table(&self, name: &str) -> Option<(usize, usize)> {
        let headers = self.headers();
        let at = headers.iter().position(|(_, n)| n == name)?;
        let start = headers[at].0;
        let end = headers.get(at + 1).map_or(self.lines.len(), |(i, _)| *i);
        Some((start, end))
    }

    pub fn has_table(&self, name: &str) -> bool {
        self.table(name).is_some()
    }

    fn key_line(&self, table: &str, key: &str) -> Option<usize> {
        let (start, end) = self.table(table)?;
        let in_string = self.in_string();
        (start + 1..end).find(|&i| {
            !in_string[i]
                && self.lines[i]
                    .trim_start()
                    .strip_prefix(key)
                    .is_some_and(|rest| rest.trim_start().starts_with('='))
        })
    }

    /// Adds `[name]` with `body` at the end, unless it is there. Whether it changed anything.
    pub fn ensure_table(&mut self, name: &str, body: &[&str]) -> bool {
        if self.has_table(name) {
            return false;
        }
        if self.lines.last().is_some_and(|l| !l.trim().is_empty()) {
            self.lines.push(String::new());
        }
        self.lines.push(format!("[{name}]"));
        self.lines.extend(body.iter().map(|l| (*l).to_string()));
        self.trailing_newline = true;
        true
    }

    /// Removes `[name]` and its sub-tables (`[name.x]`): each header and its keys. Comments
    /// after a table's last key stay, since they usually describe what follows.
    pub fn remove_table(&mut self, name: &str) -> bool {
        let prefix = format!("{name}.");
        let mut changed = false;
        loop {
            let headers = self.headers();
            let Some(at) = headers.iter().position(|(_, n)| n == name || n.starts_with(&prefix)) else {
                return changed;
            };
            let start = headers[at].0;
            let end = headers.get(at + 1).map_or(self.lines.len(), |(i, _)| *i);
            let last = (start + 1..end)
                .rev()
                .find(|&i| {
                    let t = self.lines[i].trim();
                    !t.is_empty() && !t.starts_with('#')
                })
                .unwrap_or(start);
            let mut stop = last + 1;
            // One blank line after the table goes with it.
            if stop < self.lines.len() && self.lines[stop].trim().is_empty() {
                stop += 1;
            }
            self.lines.drain(start..stop);
            // Don't leave two blank lines, or one at the end, where the table was.
            if start > 0
                && self.lines[start - 1].trim().is_empty()
                && self.lines.get(start).is_none_or(|l| l.trim().is_empty())
            {
                self.lines.remove(start - 1);
            }
            changed = true;
        }
    }

    /// Removes `[name]` when it holds no keys and no sub-tables: what `disable` leaves behind.
    pub fn remove_table_if_empty(&mut self, name: &str) -> bool {
        self.remove_table_if_only(name, &[])
    }

    /// Removes `[name]` when its keys are exactly `body` (what `enable` wrote) and it has no
    /// sub-tables. Anything the user added keeps the table.
    pub fn remove_table_if_only(&mut self, name: &str, body: &[&str]) -> bool {
        let Some((start, end)) = self.table(name) else {
            return false;
        };
        let keys: Vec<&str> = (start + 1..end)
            .map(|i| self.lines[i].trim())
            .filter(|t| !t.is_empty() && !t.starts_with('#'))
            .collect();
        let wrote: Vec<&str> = body.iter().map(|l| l.trim()).collect();
        let prefix = format!("{name}.");
        keys == wrote && !self.headers().iter().any(|(_, n)| n.starts_with(&prefix)) && self.remove_table(name)
    }

    /// Sets `key = value` (`value` already TOML) in `[table]`, adding the table when missing.
    pub fn set_key(&mut self, table: &str, key: &str, value: &str, comment: &str) -> bool {
        let line = if comment.is_empty() {
            format!("{key} = {value}")
        } else {
            format!("{key} = {value}  # {comment}")
        };
        if let Some(i) = self.key_line(table, key) {
            let current = self.lines[i].split('#').next().unwrap_or("").trim();
            if current == format!("{key} = {value}") {
                return false;
            }
            self.lines[i] = line;
            return true;
        }
        if let Some((start, _)) = self.table(table) {
            self.lines.insert(start + 1, line);
        } else {
            self.ensure_table(table, &[&line]);
        }
        true
    }

    pub fn remove_key(&mut self, table: &str, key: &str) -> bool {
        match self.key_line(table, key) {
            Some(i) => {
                self.lines.remove(i);
                true
            }
            None => false,
        }
    }
}

/// What an edit did.
#[derive(Debug, Serialize)]
pub struct Change {
    pub part: Part,
    pub on: bool,
    /// False when the part already was that way.
    pub changed: bool,
    pub notes: Vec<String>,
}

/// Is `part` on in `config`?
pub fn is_on(config: &Config, part: Part) -> bool {
    match part {
        Part::Prs => config.scm.github.is_some(),
        Part::Triggers => config.triggers.github.is_some(),
        Part::Slack => config.comm.slack.is_some(),
        Part::GhLogin => config.ronin.github_cli_login,
        Part::AzLogin => config
            .trackers
            .azure_devops
            .as_ref()
            .is_some_and(|a| a.auth == AzureAuth::AzureCli),
        Part::Mcp => false,
        _ => config.modes.development.engine.as_deref() == part.engine(),
    }
}

/// The `[agents.<engine>]` lines `enable` writes when the table is missing.
fn engine_body(config: &Config, engine: &str) -> &'static [&'static str] {
    match engine {
        "claude_code" => &["auth = \"login\"  # your Claude login on this machine"],
        "aider" if config.llm.default_provider() == LlmBackend::Anthropic => &["keys = [\"anthropic\"]"],
        "aider" => &["keys = [\"openai\"]"],
        _ => &[],
    }
}

/// The config text with `part` switched `on` or off, checked by parsing it again. Not for
/// [`Part::Mcp`], which is not in the config.
pub fn edit(text: &str, config: &Config, part: Part, on: bool) -> Result<(String, Change)> {
    let mut doc = Doc::parse(text);
    let mut notes = Vec::new();
    let refuse = |why: &str| Err(RoninError::invalid_input(why.to_string()));
    match (part, on) {
        (Part::Mcp, _) => return refuse("mcp is not in the config"),
        (Part::Triggers, true) if config.trackers.github.is_none() => {
            return refuse("triggers need GitHub Issues as a tracker ([trackers.github]); run `ronin setup`");
        }
        (Part::AzLogin, true) if config.trackers.azure_devops.is_none() => {
            return refuse("az-login needs Azure DevOps as a tracker ([trackers.azure_devops]); run `ronin setup`");
        }
        (Part::Prs, true) => {
            doc.ensure_table("scm.github", &[]);
        }
        (Part::Prs, false) => {
            doc.remove_table("scm.github");
            notes.push("Changes stay on local branches; Ronin opens no pull requests.".into());
        }
        (Part::Triggers, true) => {
            doc.ensure_table("triggers.github", &[]);
            notes.push("`ronin serve` picks them up; only you may trigger runs unless [triggers] allowed_users says otherwise.".into());
        }
        (Part::Triggers, false) => {
            doc.remove_table("triggers.github");
        }
        (Part::Slack, true) => {
            doc.ensure_table("comm.slack", &[]);
            notes.push("Send status updates with `--reply-to slack:#channel`; each waits for your approval.".into());
        }
        (Part::Slack, false) => {
            doc.remove_table("comm.slack");
        }
        (Part::GhLogin, true) => {
            doc.set_key(
                "ronin",
                "github_cli_login",
                "true",
                "github_token from your GitHub CLI sign-in",
            );
        }
        (Part::GhLogin, false) => {
            doc.remove_key("ronin", "github_cli_login");
        }
        (Part::AzLogin, true) => {
            doc.set_key(
                "trackers.azure_devops",
                "auth",
                "\"azure_cli\"",
                "your Azure CLI sign-in (az login)",
            );
        }
        (Part::AzLogin, false) => {
            doc.remove_key("trackers.azure_devops", "auth");
            notes.push("Azure DevOps now needs a personal access token: ronin secrets set azure_devops_pat".into());
        }
        (_, true) => {
            let engine = part.engine().unwrap_or_default();
            doc.set_key("modes.development", "engine", &format!("\"{engine}\""), "");
            doc.ensure_table(&format!("agents.{engine}"), engine_body(config, engine));
        }
        (_, false) => {
            if is_on(config, part) {
                let engine = part.engine().unwrap_or_default();
                doc.remove_key("modes.development", "engine");
                doc.remove_table_if_empty("modes.development");
                doc.remove_table_if_only(&format!("agents.{engine}"), engine_body(config, engine));
                notes.push("Ronin's built-in engine writes the code again.".into());
            } else {
                notes.push(format!("{} is not the engine; nothing to change.", part.name()));
            }
        }
    }
    let new = doc.text();
    let parsed = crate::config::parse(&new).map_err(|e| {
        RoninError::invalid_input(format!(
            "could not {} {} safely ({e}); nothing was written. Edit the config by hand.",
            if on { "enable" } else { "disable" },
            part.name()
        ))
    })?;
    if is_on(&parsed, part) != on {
        return Err(RoninError::invalid_input(format!(
            "the config is laid out in a way `ronin {}` cannot edit; nothing was written. Edit it by hand.",
            if on { "enable" } else { "disable" }
        )));
    }
    let changed = new != text;
    Ok((
        new,
        Change {
            part,
            on,
            changed,
            notes,
        },
    ))
}

/// Writes `text` to `path` through a temporary file, so a failure leaves the old file whole.
pub fn write(path: &Path, text: &str) -> Result<()> {
    let tmp = path.with_extension("toml.tmp");
    std::fs::write(&tmp, text)?;
    std::fs::rename(&tmp, path).inspect_err(|_| {
        let _ = std::fs::remove_file(&tmp);
    })?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::parse;

    const SETUP_CONFIG: &str = r#"# Ronin configuration, written by `ronin setup`.

[ronin]
data_dir = ".ronin"

[send]
mode = "draft_only"           # nothing leaves without your approval

[llm]
provider = "anthropic"

[llm.anthropic]
model = "claude-opus-5-5"

[trackers]
default = "github"

[trackers.github]
repos = ["you/project"]

[scm.github]                   # draft pull requests

[budget]                       # per run
max_cost = 5.0

[triggers]                     # only you (the token's owner) may trigger runs
max_runs_per_hour = 4

[triggers.github]

# Keep this comment.
[modes.review]
instructions = """
[not.a.table]
"""
"#;

    fn toggle(text: &str, part: Part, on: bool) -> (String, Change) {
        let config = parse(text).unwrap();
        edit(text, &config, part, on).unwrap_or_else(|e| panic!("{e}"))
    }

    #[test]
    fn switching_parts_off_and_on_keeps_comments_and_round_trips() {
        for part in [Part::Prs, Part::Triggers, Part::Slack, Part::GhLogin, Part::ClaudeCode] {
            let config = parse(SETUP_CONFIG).unwrap();
            let start = is_on(&config, part);
            let (flipped, change) = toggle(SETUP_CONFIG, part, !start);
            assert!(change.changed, "{part:?}");
            assert_eq!(is_on(&parse(&flipped).unwrap(), part), !start, "{part:?}");
            assert!(flipped.contains("# Keep this comment."), "{part:?}\n{flipped}");
            assert!(flipped.contains("max_runs_per_hour = 4"), "{part:?}");
            let (back, _) = toggle(&flipped, part, start);
            assert_eq!(is_on(&parse(&back).unwrap(), part), start, "{part:?}");
            // Already that way: nothing changes.
            let (same, change) = toggle(&back, part, start);
            assert!(!change.changed && same == back, "{part:?}");
        }
    }

    #[test]
    fn engines_replace_each_other_and_fall_back_to_builtin() {
        let (text, _) = toggle(SETUP_CONFIG, Part::ClaudeCode, true);
        assert!(text.contains("[agents.claude_code]\nauth = \"login\""), "{text}");
        let (text, _) = toggle(&text, Part::Aider, true);
        let config = parse(&text).unwrap();
        assert_eq!(config.modes.development.engine.as_deref(), Some("aider"));
        assert_eq!(
            config.agents.aider.unwrap().keys,
            vec![ronin_agents::AiderKey::Anthropic]
        );
        let (unchanged, change) = toggle(&text, Part::Codex, false);
        assert!(!change.changed && unchanged == text);
        let (text, _) = toggle(&text, Part::Aider, false);
        assert!(parse(&text).unwrap().modes.development.engine.is_none());
        assert!(text.contains("[agents.claude_code]"), "settings with keys are kept");

        // What enable added and disable emptied goes again: back to the file as it was.
        let (on, _) = toggle(SETUP_CONFIG, Part::Codex, true);
        let (off, _) = toggle(&on, Part::Codex, false);
        assert_eq!(off, SETUP_CONFIG);
        let (on, _) = toggle(SETUP_CONFIG, Part::Copilot, true);
        let config = parse(&on).unwrap();
        assert_eq!(config.modes.development.engine.as_deref(), Some("copilot"));
        assert_eq!(config.agents.copilot.unwrap().auth, ronin_agents::CopilotAuth::Login);
        let (off, _) = toggle(&on, Part::Copilot, false);
        assert_eq!(off, SETUP_CONFIG);
    }

    /// Every part on and off again in the full commented template (`ronin init`): the commented
    /// examples are not tables, and the file comes back as it was.
    #[test]
    fn the_full_template_survives_every_switch() {
        let template = crate::config::TEMPLATE;
        for part in ALL.into_iter().filter(|p| *p != Part::Mcp) {
            let config = parse(template).unwrap();
            let start = is_on(&config, part);
            let (flipped, _) = match edit(template, &config, part, !start) {
                Ok(done) => done,
                Err(e) if e.to_string().contains("run `ronin setup`") => continue,
                Err(e) => panic!("{part:?}: {e}"),
            };
            assert_eq!(is_on(&parse(&flipped).unwrap(), part), !start, "{part:?}");
            let (back, _) = toggle(&flipped, part, start);
            assert_eq!(back, template, "{part:?}");
        }
    }

    #[test]
    fn tables_inside_multi_line_strings_are_not_tables() {
        let doc = Doc::parse(SETUP_CONFIG);
        assert!(!doc.has_table("not.a.table"));
        assert!(doc.has_table("modes.review") && doc.has_table("triggers.github"));
    }

    #[test]
    fn what_cannot_apply_or_be_edited_safely_is_refused() {
        let text = "[ronin]\ndata_dir = \".ronin\"\n";
        let config = parse(text).unwrap();
        for part in [Part::Triggers, Part::AzLogin] {
            let err = edit(text, &config, part, true).unwrap_err().to_string();
            assert!(err.contains("run `ronin setup`"), "{err}");
        }
        // An inline table the line editor does not see: it adds a duplicate, the parse fails,
        // and nothing is returned to write.
        let text = "comm = { slack = { default_channel = \"#x\" } }\n";
        let config = parse(text).unwrap();
        let err = edit(text, &config, Part::Slack, false).unwrap_err().to_string();
        assert!(err.contains("nothing was written"), "{err}");
    }

    #[test]
    fn azure_login_switches_the_auth_key() {
        let text = "[trackers.azure_devops]\norg_url = \"https://dev.azure.com/acme\"\nproject = \"P\"\n";
        let (on, _) = toggle(text, Part::AzLogin, true);
        assert!(on.contains("auth = \"azure_cli\""), "{on}");
        let (off, change) = toggle(&on, Part::AzLogin, false);
        assert_eq!(off, text);
        assert!(change.notes.iter().any(|n| n.contains("azure_devops_pat")));
    }

    #[tokio::test]
    async fn status_lists_settings_and_parts_without_secrets() {
        let loaded = Loaded {
            config: parse(SETUP_CONFIG).unwrap(),
            path: Some(PathBuf::from("/x/config.toml")),
            root: PathBuf::from("/x"),
        };
        let secrets = Secrets::new(None, false).unwrap();
        let status = status(&loaded, &secrets, None, |p| p == "codex").await.unwrap();
        let text = render_status(&status);
        assert!(text.contains("drafts only"), "{text}");
        assert!(text.contains("GitHub Issues you/project"), "{text}");
        let state = |part| status.parts.iter().find(|p| p.part == part).unwrap().on;
        assert_eq!(state(Part::Prs), Some(true));
        assert_eq!(state(Part::Triggers), Some(true));
        assert_eq!(state(Part::Slack), Some(false));
        assert_eq!(state(Part::AzLogin), None, "no Azure tracker");
        assert_eq!(state(Part::Mcp), None, "Claude Code not installed");
        assert_eq!(state(Part::Codex), Some(false), "installed, not the engine");
        assert_eq!(state(Part::Gemini), None, "not installed");
        assert_eq!(state(Part::Copilot), None, "not installed");
    }
}
