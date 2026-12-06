//! Where Ronin's credentials come from, first match wins:
//!
//! 1. `RONIN_<NAME>` environment variables;
//! 2. a `.env` file next to the config;
//! 3. the OS keyring (service `ronin`);
//! 4. the variables the providers' own tools read: `ANTHROPIC_API_KEY`, `OPENAI_API_KEY`,
//!    `GEMINI_API_KEY`, `COPILOT_GITHUB_TOKEN`;
//! 5. for `github_token`, when `[ronin] github_cli_login = true`: the GitHub CLI's sign-in
//!    (`gh auth token`), asked once per process and never stored.
//!
//! Values are never printed; every loaded value is handed to the redactor so it cannot reach a
//! log, prompt, draft or error.

use std::collections::{BTreeMap, HashMap};
use std::path::Path;

use async_trait::async_trait;
use ronin_core::secret::{EnvSecretStore, Secret, SecretStore};
use ronin_core::{Result, RoninError};

pub const KEYRING_SERVICE: &str = "ronin";

/// Every secret Ronin reads, with what it is for.
pub const KNOWN: &[(&str, &str)] = &[
    (
        "openai_api_key",
        "OpenAI (or compatible) API key ([llm.openai]; Codex with auth = \"api_key\"; Aider)",
    ),
    (
        "anthropic_api_key",
        "Anthropic API key for Claude ([llm.anthropic]; Claude Code with auth = \"api_key\"; Aider)",
    ),
    (
        "gemini_api_key",
        "Gemini API key for Gemini CLI ([agents.gemini] auth = \"api_key\")",
    ),
    (
        "copilot_github_token",
        "Fine-grained GitHub token with only \"Copilot Requests\" for Copilot CLI ([agents.copilot] auth = \"api_key\")",
    ),
    (
        "jira_token",
        "Jira API token (Cloud) or personal access token (Data Center)",
    ),
    (
        "github_token",
        "GitHub token: contents, pull requests, issues (fine-grained recommended)",
    ),
    (
        "azure_devops_pat",
        "Azure DevOps personal access token (Work Items: Read)",
    ),
    ("linear_api_key", "Linear personal API key (lin_api_…) or OAuth token"),
    ("slack_bot_token", "Slack bot token, xoxb-…"),
    ("mongo_uri", "MongoDB connection string (store.backend = \"mongo\")"),
    (
        "qdrant_api_key",
        "Qdrant API key (memory.backend = \"qdrant\", optional)",
    ),
    (
        "api_token",
        "Bearer token that allows changes through `ronin serve --api`",
    ),
];

/// The variable each provider's own tools read, used when no `RONIN_*` one is set.
const STANDARD_ENV: &[(&str, &str)] = &[
    ("anthropic_api_key", "ANTHROPIC_API_KEY"),
    ("openai_api_key", "OPENAI_API_KEY"),
    ("gemini_api_key", "GEMINI_API_KEY"),
    ("copilot_github_token", "COPILOT_GITHUB_TOKEN"),
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Source {
    Env,
    DotEnv,
    Keyring,
    /// A provider's own variable, e.g. `ANTHROPIC_API_KEY`.
    StandardEnv(&'static str),
    /// `gh auth token`.
    GitHubCli,
}

impl std::fmt::Display for Source {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Env => "environment",
            Self::DotEnv => ".env file",
            Self::Keyring => "OS keyring",
            Self::StandardEnv(var) => return write!(f, "environment ({var})"),
            Self::GitHubCli => "GitHub CLI sign-in",
        })
    }
}

pub struct Secrets {
    env: EnvSecretStore,
    dotenv: HashMap<String, String>,
    keyring: bool,
    /// `Some` when `github_token` may come from the GitHub CLI; filled on first use.
    github_cli: Option<tokio::sync::OnceCell<Option<Secret>>>,
}

impl Secrets {
    /// `dotenv`: the `.env` file to read, if it exists. Only `RONIN_*` keys are used.
    pub fn new(dotenv: Option<&Path>, keyring: bool) -> Result<Self> {
        let dotenv = match dotenv {
            Some(path) if path.is_file() => parse_dotenv(&std::fs::read_to_string(path)?),
            _ => HashMap::new(),
        };
        Ok(Self {
            env: EnvSecretStore::new(),
            dotenv,
            keyring: keyring && !keyring_off(std::env::var("RONIN_KEYRING").ok().as_deref()),
            github_cli: None,
        })
    }

    /// Lets `github_token` fall back to the GitHub CLI's sign-in (`[ronin] github_cli_login`).
    #[must_use]
    pub fn with_github_cli(mut self, enabled: bool) -> Self {
        self.github_cli = enabled.then(tokio::sync::OnceCell::new);
        self
    }

    pub fn var_name(&self, name: &str) -> String {
        self.env.var_name(name)
    }

    /// The value and where it came from.
    pub async fn lookup(&self, name: &str) -> Result<Option<(Secret, Source)>> {
        if let Some(value) = self.env.get(name).await? {
            return Ok(Some((value, Source::Env)));
        }
        if let Some(value) = self.dotenv.get(&self.var_name(name)).filter(|v| !v.is_empty()) {
            return Ok(Some((Secret::new(value.clone()), Source::DotEnv)));
        }
        if self.keyring {
            let name = name.to_string();
            let found = tokio::task::spawn_blocking(move || keyring_get(&name))
                .await
                .map_err(|e| RoninError::Other(format!("keyring thread: {e}")))??;
            if let Some(value) = found {
                return Ok(Some((value, Source::Keyring)));
            }
        }
        if let Some((_, var)) = STANDARD_ENV.iter().find(|(n, _)| *n == name)
            && let Ok(value) = std::env::var(var)
            && !value.trim().is_empty()
        {
            return Ok(Some((Secret::new(value.trim()), Source::StandardEnv(var))));
        }
        if name == "github_token"
            && let Some(cell) = &self.github_cli
            && let Some(token) = cell.get_or_init(crate::logins::github_cli_token).await
        {
            return Ok(Some((token.clone(), Source::GitHubCli)));
        }
        Ok(None)
    }

    /// Which known secrets are set, and where. Never the values.
    pub async fn status(&self) -> Result<BTreeMap<&'static str, Option<Source>>> {
        let mut out = BTreeMap::new();
        for (name, _) in KNOWN {
            out.insert(*name, self.lookup(name).await?.map(|(_, source)| source));
        }
        Ok(out)
    }
}

#[async_trait]
impl SecretStore for Secrets {
    async fn get(&self, name: &str) -> Result<Option<Secret>> {
        Ok(self.lookup(name).await?.map(|(value, _)| value))
    }

    async fn set(&self, name: &str, value: &Secret) -> Result<()> {
        check_name(name)?;
        let (name, value) = (name.to_string(), value.expose().to_string());
        tokio::task::spawn_blocking(move || entry(&name)?.set_password(&value).map_err(|e| keyring_error(&name, &e)))
            .await
            .map_err(|e| RoninError::Other(format!("keyring thread: {e}")))?
    }

    async fn delete(&self, name: &str) -> Result<()> {
        check_name(name)?;
        let name = name.to_string();
        tokio::task::spawn_blocking(move || match entry(&name)?.delete_credential() {
            Ok(()) | Err(keyring::Error::NoEntry) => Ok(()),
            Err(e) => Err(keyring_error(&name, &e)),
        })
        .await
        .map_err(|e| RoninError::Other(format!("keyring thread: {e}")))?
    }
}

pub fn check_name(name: &str) -> Result<()> {
    if KNOWN.iter().any(|(known, _)| *known == name) {
        Ok(())
    } else {
        let names: Vec<&str> = KNOWN.iter().map(|(n, _)| *n).collect();
        Err(RoninError::invalid_input(format!(
            "unknown secret `{name}`; expected one of: {}",
            names.join(", ")
        )))
    }
}

fn entry(name: &str) -> Result<keyring::Entry> {
    keyring::Entry::new(KEYRING_SERVICE, name).map_err(|e| keyring_error(name, &e))
}

fn keyring_error(name: &str, e: &keyring::Error) -> RoninError {
    RoninError::Config(format!("OS keyring ({KEYRING_SERVICE}/{name}): {e}"))
}

fn keyring_get(name: &str) -> Result<Option<Secret>> {
    match entry(name)?.get_password() {
        Ok(value) if value.is_empty() => Ok(None),
        Ok(value) => Ok(Some(Secret::new(value))),
        Err(keyring::Error::NoEntry) => Ok(None),
        // No keyring on this machine (headless Linux, containers): fall back to env quietly.
        Err(keyring::Error::PlatformFailure(e)) | Err(keyring::Error::NoStorageAccess(e)) => {
            tracing::debug!(secret = name, error = %e, "OS keyring unavailable");
            Ok(None)
        }
        Err(e) => Err(keyring_error(name, &e)),
    }
}

/// `KEY=value` lines; `#` comments, `export ` prefixes and matching quotes are understood.
/// Only `RONIN_*` keys are kept: the file is for Ronin's secrets, not the whole environment.
pub fn parse_dotenv(text: &str) -> HashMap<String, String> {
    let mut out = HashMap::new();
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let line = line.strip_prefix("export ").unwrap_or(line);
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        let key = key.trim();
        if !key.starts_with("RONIN_") {
            continue;
        }
        let value = value.trim();
        let value = match value.as_bytes() {
            [b'"', .., b'"'] | [b'\'', .., b'\''] if value.len() >= 2 => &value[1..value.len() - 1],
            _ => value.split(" #").next().unwrap_or("").trim_end(),
        };
        out.insert(key.to_string(), value.to_string());
    }
    out
}

/// `RONIN_KEYRING=off` (or `0`, `false`, `no`): never touch the OS keyring, whatever the config
/// says. For machines without one (CI, containers) and for tests that must not see your keys.
fn keyring_off(value: Option<&str>) -> bool {
    value.is_some_and(|v| matches!(v.trim().to_ascii_lowercase().as_str(), "off" | "0" | "false" | "no"))
}

#[cfg(test)]
mod tests {
    #[test]
    fn ronin_keyring_off_turns_the_keyring_off() {
        for v in ["off", "0", "false", "NO", " off "] {
            assert!(keyring_off(Some(v)), "{v}");
        }
        for v in [None, Some("on"), Some("1"), Some("")] {
            assert!(!keyring_off(v), "{v:?}");
        }
    }

    use super::*;

    #[test]
    fn dotenv_parsing() {
        let parsed = parse_dotenv(
            "# comment\nRONIN_OPENAI_API_KEY=sk-abc # trailing\nexport RONIN_JIRA_TOKEN=\"with # hash\"\n\
             PATH=/evil\nRONIN_EMPTY=\nnot a line\nRONIN_SINGLE='x y'\n",
        );
        assert_eq!(parsed.get("RONIN_OPENAI_API_KEY").map(String::as_str), Some("sk-abc"));
        assert_eq!(parsed.get("RONIN_JIRA_TOKEN").map(String::as_str), Some("with # hash"));
        assert_eq!(parsed.get("RONIN_SINGLE").map(String::as_str), Some("x y"));
        assert_eq!(parsed.get("RONIN_EMPTY").map(String::as_str), Some(""));
        assert!(!parsed.contains_key("PATH"), "only RONIN_ keys are read");
    }

    #[test]
    fn names_are_checked() {
        assert!(check_name("openai_api_key").is_ok());
        assert!(check_name("OPENAI").is_err());
    }
}
