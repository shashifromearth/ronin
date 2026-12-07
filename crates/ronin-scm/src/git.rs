//! Running the `git` binary: fixed argument lists, no shell, a scrubbed environment, a timeout,
//! and redacted errors.
//!
//! Shelling out to git (rather than linking libgit2) means Ronin uses exactly the user's git:
//! credential helpers, SSH agent, signing config, hooks and all.
//!
//! * The environment is cleared and rebuilt from [`PASSTHROUGH_ENV`] plus what git needs for
//!   credentials (SSH agent, askpass, proxies). Tokens in the parent's environment never reach
//!   hooks.
//! * Prompts are disabled (`GIT_TERMINAL_PROMPT=0`): a missing credential fails fast instead of
//!   hanging a run.
//! * Configuration Ronin injects (a host-scoped auth header, `protocol.ext.allow=never`) goes in
//!   `GIT_CONFIG_*` variables, not `-c` arguments, so it never shows up in a process listing.

use std::path::Path;
use std::process::Stdio;
use std::time::Duration;

use ronin_core::secret::{Redactor, Secret};
use ronin_core::workspace::PASSTHROUGH_ENV;
use ronin_core::{Result, RoninError};
use tokio::io::AsyncWriteExt;
use tokio::process::Command;

/// What git needs beyond the workspace passthrough list to reach a remote as the user.
const GIT_PASSTHROUGH_ENV: &[&str] = &[
    "SSH_AUTH_SOCK",
    "SSH_AGENT_PID",
    "GIT_SSH",
    "GIT_SSH_COMMAND",
    "GIT_ASKPASS",
    "SSH_ASKPASS",
    "XDG_CONFIG_HOME",
    "GIT_CONFIG_GLOBAL",
    "GIT_CONFIG_NOSYSTEM",
    "GNUPGHOME",
    "HTTP_PROXY",
    "HTTPS_PROXY",
    "NO_PROXY",
    "http_proxy",
    "https_proxy",
    "no_proxy",
    "GIT_EXEC_PATH",
];

/// Output kept in an error message.
const MAX_ERROR_CHARS: usize = 1_500;

/// One git invocation's result.
#[derive(Debug, Clone)]
pub struct GitOutput {
    pub code: Option<i32>,
    pub stdout: String,
    pub stderr: String,
}

impl GitOutput {
    pub fn success(&self) -> bool {
        self.code == Some(0)
    }
}

pub struct GitRunner {
    program: String,
    timeout: Duration,
    /// Injected through `GIT_CONFIG_COUNT`/`GIT_CONFIG_KEY_n`/`GIT_CONFIG_VALUE_n`.
    config: Vec<(String, Secret)>,
    redactor: Redactor,
}

impl GitRunner {
    pub fn new(program: impl Into<String>, timeout: Duration) -> Self {
        Self {
            program: program.into(),
            timeout,
            config: vec![
                // `ext::` URLs run arbitrary commands; git refuses them by default, and so do we.
                ("protocol.ext.allow".into(), Secret::new("never")),
                ("core.quotepath".into(), Secret::new("false")),
                // Check out and compare the committed bytes, whatever the user's global
                // core.autocrlf says: a CRLF conversion corrupts files git takes for text (ASCII
                // PDFs, fixtures) and fails tests that pass in CI. The repo's own .gitattributes
                // still applies.
                ("core.autocrlf".into(), Secret::new("false")),
                ("advice.detachedHead".into(), Secret::new("false")),
            ],
            redactor: Redactor::new(),
        }
    }

    /// Sends `Authorization: Basic base64(user:token)` to URLs under `url_prefix` only (git's
    /// `http.<url>.extraHeader`), for HTTPS clones, fetches and pushes.
    pub fn add_http_auth(&mut self, url_prefix: &str, user: &str, token: &Secret) {
        let encoded = ronin_http::base64(format!("{user}:{}", token.expose()).as_bytes());
        self.redactor.add_secret(token);
        self.redactor.add_secret(&Secret::new(encoded.clone()));
        self.config.push((
            format!("http.{url_prefix}.extraHeader"),
            Secret::new(format!("Authorization: Basic {encoded}")),
        ));
    }

    pub fn redact(&self, text: &str) -> String {
        self.redactor.scrub(text)
    }

    /// Runs git in `dir`. A non-zero exit is returned, not raised.
    pub async fn run(&self, dir: &Path, args: &[&str], stdin: Option<&str>, env: &[(&str, &str)]) -> Result<GitOutput> {
        let mut command = Command::new(&self.program);
        command
            .current_dir(dir)
            .args(args)
            .env_clear()
            .stdin(if stdin.is_some() { Stdio::piped() } else { Stdio::null() })
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        for name in PASSTHROUGH_ENV.iter().chain(GIT_PASSTHROUGH_ENV) {
            if let Some(value) = std::env::var_os(name) {
                command.env(name, value);
            }
        }
        command
            .env("GIT_TERMINAL_PROMPT", "0")
            .env("GCM_INTERACTIVE", "never")
            .env("LC_ALL", "C")
            .env("RONIN", "1")
            .env("GIT_CONFIG_COUNT", self.config.len().to_string());
        for (i, (key, value)) in self.config.iter().enumerate() {
            command
                .env(format!("GIT_CONFIG_KEY_{i}"), key)
                .env(format!("GIT_CONFIG_VALUE_{i}"), value.expose());
        }
        for (key, value) in env {
            command.env(key, value);
        }

        let what = args.first().copied().unwrap_or("");
        let mut child = command
            .spawn()
            .map_err(|e| RoninError::provider("git", format!("cannot run `{}`: {e}", self.program)))?;
        if let (Some(text), Some(mut pipe)) = (stdin, child.stdin.take()) {
            pipe.write_all(text.as_bytes()).await?;
            drop(pipe);
        }
        let output = match tokio::time::timeout(self.timeout, child.wait_with_output()).await {
            Ok(output) => output?,
            Err(_) => {
                return Err(RoninError::Provider {
                    provider: "git".into(),
                    message: format!("git {what} timed out after {}s", self.timeout.as_secs()),
                    status: None,
                    retryable: true,
                });
            }
        };
        Ok(GitOutput {
            code: output.status.code(),
            stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
        })
    }

    /// Runs git and returns stdout; a non-zero exit is an error carrying git's (redacted) stderr.
    pub async fn ok(&self, dir: &Path, args: &[&str]) -> Result<String> {
        self.ok_with(dir, args, None, &[]).await
    }

    pub async fn ok_with(
        &self,
        dir: &Path,
        args: &[&str],
        stdin: Option<&str>,
        env: &[(&str, &str)],
    ) -> Result<String> {
        let output = self.run(dir, args, stdin, env).await?;
        if output.success() {
            Ok(output.stdout)
        } else {
            Err(self.failure(args, &output))
        }
    }

    pub fn failure(&self, args: &[&str], output: &GitOutput) -> RoninError {
        let what = args.iter().take(2).copied().collect::<Vec<_>>().join(" ");
        let text = if output.stderr.trim().is_empty() {
            &output.stdout
        } else {
            &output.stderr
        };
        let text = tail(text.trim(), MAX_ERROR_CHARS);
        RoninError::Provider {
            provider: "git".into(),
            message: self.redact(&format!("git {what} failed ({}): {text}", exit(output.code))),
            status: None,
            retryable: transient(&text),
        }
    }
}

fn exit(code: Option<i32>) -> String {
    code.map_or_else(|| "killed".to_string(), |c| format!("exit {c}"))
}

fn tail(text: &str, max: usize) -> String {
    let count = text.chars().count();
    if count <= max {
        return text.to_string();
    }
    let skip = count - max;
    format!("…{}", text.chars().skip(skip).collect::<String>())
}

/// Network trouble worth a retry, as opposed to a rejected push or a bad ref.
fn transient(stderr: &str) -> bool {
    let s = stderr.to_ascii_lowercase();
    [
        "could not resolve host",
        "connection timed out",
        "connection reset",
        "operation timed out",
        "early eof",
        "the remote end hung up unexpectedly",
        "http 502",
        "http 503",
        "http 504",
        "error: 502",
        "error: 503",
        "unable to access",
    ]
    .iter()
    .any(|needle| s.contains(needle))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classifies_transient_failures() {
        assert!(transient(
            "fatal: unable to access 'https://github.com/a/b.git/': Could not resolve host: github.com"
        ));
        assert!(!transient(
            " ! [rejected]        ronin/feat/x -> ronin/feat/x (non-fast-forward)"
        ));
        assert_eq!(tail("abcdef", 3), "…def");
    }

    #[test]
    fn auth_headers_are_redacted() {
        let mut git = GitRunner::new("git", Duration::from_secs(5));
        git.add_http_auth(
            "https://github.com/",
            "x-access-token",
            &Secret::new("ghs_token_value_123456"),
        );
        let (key, value) = git.config.last().unwrap();
        assert_eq!(key, "http.https://github.com/.extraHeader");
        let encoded = value.expose().trim_start_matches("Authorization: Basic ").to_string();
        let scrubbed = git.redact(&format!("header {encoded} and token ghs_token_value_123456"));
        assert!(
            !scrubbed.contains(&encoded) && !scrubbed.contains("ghs_token_value_123456"),
            "{scrubbed}"
        );
    }
}
