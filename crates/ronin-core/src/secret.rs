//! Secrets: a wrapper that will not print itself, a store trait, and a redactor.
//!
//! `Secret` implements neither `Serialize` nor a revealing `Debug`/`Display`, so it cannot end up
//! in a log line, a stored record or an API response by accident. The keyring-backed store lives
//! in the CLI crate; this crate ships an environment fallback.

use std::borrow::Cow;
use std::fmt;
use std::sync::LazyLock;

use async_trait::async_trait;
use regex::{Captures, Regex};
use serde::{Deserialize, Deserializer};

use crate::{Result, RoninError};

#[derive(Clone, PartialEq, Eq)]
pub struct Secret(String);

impl Secret {
    pub fn new(value: impl Into<String>) -> Self {
        Self(value.into())
    }

    /// The only way to read the value. Grep for `expose(` to audit every use.
    pub fn expose(&self) -> &str {
        &self.0
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

impl fmt::Debug for Secret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Secret(***)")
    }
}

impl fmt::Display for Secret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("***")
    }
}

impl<'de> Deserialize<'de> for Secret {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> std::result::Result<Self, D::Error> {
        String::deserialize(deserializer).map(Secret)
    }
}

#[async_trait]
pub trait SecretStore: Send + Sync {
    async fn get(&self, name: &str) -> Result<Option<Secret>>;
    async fn set(&self, name: &str, value: &Secret) -> Result<()>;
    async fn delete(&self, name: &str) -> Result<()>;
}

/// Reads `RONIN_<NAME>` environment variables (`jira.token` → `RONIN_JIRA_TOKEN`). Read-only:
/// for CI and containers where no OS keyring exists.
#[derive(Debug, Clone)]
pub struct EnvSecretStore {
    prefix: String,
}

impl Default for EnvSecretStore {
    fn default() -> Self {
        Self {
            prefix: "RONIN_".to_string(),
        }
    }
}

impl EnvSecretStore {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn var_name(&self, name: &str) -> String {
        let suffix: String = name
            .chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() {
                    c.to_ascii_uppercase()
                } else {
                    '_'
                }
            })
            .collect();
        format!("{}{suffix}", self.prefix)
    }
}

#[async_trait]
impl SecretStore for EnvSecretStore {
    async fn get(&self, name: &str) -> Result<Option<Secret>> {
        Ok(std::env::var(self.var_name(name))
            .ok()
            .filter(|v| !v.is_empty())
            .map(Secret))
    }

    async fn set(&self, _name: &str, _value: &Secret) -> Result<()> {
        Err(RoninError::Unsupported(
            "environment secrets are read-only; use the keyring store".into(),
        ))
    }

    async fn delete(&self, _name: &str) -> Result<()> {
        Err(RoninError::Unsupported(
            "environment secrets are read-only; use the keyring store".into(),
        ))
    }
}

/// Scrubs known secret values and common credential shapes from text before it is logged, stored,
/// drafted or sent to an LLM.
#[derive(Clone, Default)]
pub struct Redactor {
    known: Vec<String>,
}

impl fmt::Debug for Redactor {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Redactor")
            .field("known_secrets", &self.known.len())
            .finish()
    }
}

/// The result of a redaction pass.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Redaction {
    pub text: String,
    pub hits: usize,
}

static PATTERNS: LazyLock<Vec<(Regex, &'static str)>> = LazyLock::new(|| {
    let rules: &[(&str, &str)] = &[
        (
            r"-----BEGIN [A-Z ]*PRIVATE KEY-----[\s\S]*?-----END [A-Z ]*PRIVATE KEY-----",
            "[REDACTED PRIVATE KEY]",
        ),
        // Credentials in any URL scheme: https, git, mongodb+srv, postgres, amqp…
        (r"(?i)\b([a-z][a-z0-9+.-]*://)[^\s/:@]+:[^\s/@]+@", "${1}[REDACTED]@"),
        (
            r"https://hooks\.slack\.com/services/[A-Za-z0-9/_-]+",
            "https://hooks.slack.com/services/[REDACTED]",
        ),
        (r"(?i)\b(bearer|basic)\s+[A-Za-z0-9._~+/=-]{12,}", "${1} [REDACTED]"),
        (
            r"\b(?:gh[pousr]_[A-Za-z0-9]{20,}|github_pat_[A-Za-z0-9_]{20,})",
            "[REDACTED]",
        ),
        (r"\bglpat-[A-Za-z0-9_-]{20,}", "[REDACTED]"),
        (r"\bxox[abprse]-[A-Za-z0-9-]{10,}", "[REDACTED]"),
        (r"\bsk-(?:ant-|proj-)?[A-Za-z0-9_-]{20,}", "[REDACTED]"),
        (r"\bATATT[A-Za-z0-9_=-]{20,}", "[REDACTED]"),
        (r"\bAKIA[0-9A-Z]{16}\b", "[REDACTED]"),
        (
            r"\beyJ[A-Za-z0-9_-]{8,}\.[A-Za-z0-9_-]{8,}\.[A-Za-z0-9_-]{8,}",
            "[REDACTED]",
        ),
        (
            r#"(?i)\b((?:api[_-]?key|access[_-]?token|auth[_-]?token|client[_-]?secret|secret|password|passwd|pwd|token)["']?\s*[:=]\s*)(["']?)[^\s"',;]{6,}"#,
            "${1}${2}[REDACTED]",
        ),
    ];
    rules
        .iter()
        .map(|(pattern, replacement)| (Regex::new(pattern).expect("redaction patterns are valid"), *replacement))
        .collect()
});

impl Redactor {
    pub const MASK: &'static str = "[REDACTED]";

    pub fn new() -> Self {
        Self::default()
    }

    #[must_use]
    pub fn with_secret(mut self, secret: &Secret) -> Self {
        self.add_secret(secret);
        self
    }

    /// Very short values are ignored: masking every "abc" in a diff would destroy it.
    pub fn add_secret(&mut self, secret: &Secret) {
        let value = secret.expose();
        if value.len() >= 6 && !self.known.iter().any(|k| k == value) {
            self.known.push(value.to_string());
            // Longest first, so a secret that contains another is masked whole.
            self.known.sort_by_key(|k| std::cmp::Reverse(k.len()));
        }
    }

    pub fn redact(&self, text: &str) -> Redaction {
        let mut hits = 0;
        let mut out = text.to_string();
        for known in &self.known {
            let n = out.matches(known.as_str()).count();
            if n > 0 {
                hits += n;
                out = out.replace(known.as_str(), Self::MASK);
            }
        }
        for (re, replacement) in PATTERNS.iter() {
            let replaced = re.replace_all(&out, |caps: &Captures<'_>| {
                hits += 1;
                let mut dst = String::new();
                caps.expand(replacement, &mut dst);
                dst
            });
            if let Cow::Owned(s) = replaced {
                out = s;
            }
        }
        Redaction { text: out, hits }
    }

    pub fn scrub(&self, text: &str) -> String {
        self.redact(text).text
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn secrets_never_print() {
        let s = Secret::new("hunter2-very-secret");
        assert_eq!(format!("{s} {s:?}"), "*** Secret(***)");
        let r = Redactor::new().with_secret(&s);
        assert!(!format!("{r:?}").contains("hunter2"));
    }

    #[test]
    fn masks_known_values_and_token_shapes() {
        let s = Secret::new("my-jira-token-123");
        let r = Redactor::new().with_secret(&s);
        let text = concat!(
            "jira my-jira-token-123\n",
            "gh ghp_abcdefghijklmnopqrstuvwxyz0123\n",
            "slack xoxb-1234567890-abcdefghij\n",
            "openai sk-proj-abcdefghijklmnopqrstuvwxyz\n",
            "Authorization: Bearer abcdefghijklmnop.qrstu\n",
            "url https://bob:pa55word@git.example.com/repo.git\n",
            "db mongodb+srv://ronin:s3cr3tpw@cluster0.example.net/ronin\n",
            "cfg password = \"correct-horse\"\n",
            "fine: the token count was 42\n",
        );
        let out = r.redact(text);
        for leaked in [
            "my-jira-token",
            "ghp_",
            "xoxb-",
            "sk-proj",
            "abcdefghijklmnop.qrstu",
            "pa55word",
            "s3cr3tpw",
            "correct-horse",
        ] {
            assert!(!out.text.contains(leaked), "leaked {leaked}:\n{}", out.text);
        }
        assert!(out.text.contains("Bearer [REDACTED]"));
        assert!(out.text.contains("https://[REDACTED]@git.example.com"));
        assert!(out.text.contains("password = \"[REDACTED]\""));
        assert!(out.text.contains("the token count was 42"));
        assert!(out.hits >= 7);
    }

    #[test]
    fn env_var_names() {
        assert_eq!(EnvSecretStore::new().var_name("jira.token"), "RONIN_JIRA_TOKEN");
    }
}
