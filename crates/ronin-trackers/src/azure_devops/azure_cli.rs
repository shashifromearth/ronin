//! Azure DevOps through your Azure CLI sign-in (`az login`): no personal access token to create
//! or paste, and company SSO and conditional access apply, since the sign-in is the CLI's.
//!
//! Ronin asks `az account get-access-token` for a Microsoft Entra token for Azure DevOps, keeps it
//! until five minutes before it expires, then asks again, so a long `ronin serve` keeps working.
//! The token lives in memory only.

use std::process::Stdio;
use std::time::{Duration, Instant};

use async_trait::async_trait;
use ronin_core::secret::{Redactor, Secret};
use ronin_core::workspace::resolve_program;
use ronin_core::{Result, RoninError};
use ronin_http::TokenSource;
use serde::Deserialize;
use serde_json::Value;
use tokio::sync::Mutex;

/// Azure DevOps' application id in Microsoft Entra: the resource the token is for.
pub const AZURE_DEVOPS_RESOURCE: &str = "499b84ac-1321-427f-aa17-267ca6975798";
/// Refresh this long before the token expires.
const REFRESH_MARGIN: Duration = Duration::from_secs(5 * 60);
/// When `az` does not say how long the token lasts (older versions).
const FALLBACK_LIFETIME: Duration = Duration::from_secs(30 * 60);
const AZ_TIMEOUT: Duration = Duration::from_secs(60);

/// Bearer tokens from the Azure CLI, cached until shortly before they expire.
pub struct AzureCliToken {
    program: String,
    tenant: Option<String>,
    cached: Mutex<Option<(Secret, Instant)>>,
}

#[derive(Deserialize)]
struct AzToken {
    #[serde(rename = "accessToken")]
    access_token: String,
    /// Seconds since the epoch, as a number or a string (az 2.54 and later).
    expires_on: Option<Value>,
}

impl AzureCliToken {
    /// `tenant`: the Microsoft Entra tenant, when the account is in several.
    pub fn new(tenant: Option<String>) -> Self {
        Self::with_program("az", tenant)
    }

    /// Another `az` executable (tests).
    pub fn with_program(program: impl Into<String>, tenant: Option<String>) -> Self {
        Self {
            program: program.into(),
            tenant: tenant.map(|t| t.trim().to_string()).filter(|t| !t.is_empty()),
            cached: Mutex::new(None),
        }
    }

    async fn fetch(&self) -> Result<(Secret, Duration)> {
        let mut cmd = tokio::process::Command::new(resolve_program(&self.program));
        cmd.args([
            "account",
            "get-access-token",
            "--resource",
            AZURE_DEVOPS_RESOURCE,
            "--output",
            "json",
        ]);
        if let Some(tenant) = &self.tenant {
            cmd.args(["--tenant", tenant]);
        }
        cmd.stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        let out = match tokio::time::timeout(AZ_TIMEOUT, cmd.output()).await {
            Err(_) => {
                return Err(RoninError::Config(
                    "azure devops: the Azure CLI took over 60s to hand out a token".into(),
                ));
            }
            Ok(Err(e)) if e.kind() == std::io::ErrorKind::NotFound => {
                return Err(RoninError::Config(
                    "azure devops: auth = \"azure_cli\" needs the Azure CLI (`az`) on PATH; install it and run \
                     `az login`, or use a personal access token (auth = \"pat\")"
                        .into(),
                ));
            }
            Ok(Err(e)) => return Err(RoninError::Config(format!("azure devops: could not run az: {e}"))),
            Ok(Ok(out)) => out,
        };
        if !out.status.success() {
            return Err(RoninError::Config(format!(
                "azure devops: the Azure CLI gave no token: {}",
                az_error(&String::from_utf8_lossy(&out.stderr))
            )));
        }
        parse(&out.stdout, chrono::Utc::now().timestamp())
    }
}

/// What to tell the user when `az` refuses.
fn az_error(stderr: &str) -> String {
    if stderr.contains("az login") {
        return "you are not signed in; run `az login` (it opens your browser)".into();
    }
    let line = stderr
        .lines()
        .map(str::trim)
        .find(|l| !l.is_empty())
        .unwrap_or("no details");
    let line: String = line.chars().take(300).collect();
    Redactor::new().redact(&line).text
}

/// The token and how long it lasts, from `az account get-access-token --output json`.
fn parse(stdout: &[u8], now: i64) -> Result<(Secret, Duration)> {
    let token: AzToken = serde_json::from_slice(stdout)
        .map_err(|e| RoninError::Config(format!("azure devops: unexpected output from az: {e}")))?;
    if token.access_token.trim().is_empty() {
        return Err(RoninError::Config("azure devops: az returned an empty token".into()));
    }
    let expires = token.expires_on.and_then(|v| match v {
        Value::Number(n) => n.as_i64(),
        Value::String(s) => s.trim().parse().ok(),
        _ => None,
    });
    let lifetime = match expires {
        Some(at) if at > now => Duration::from_secs((at - now) as u64),
        _ => FALLBACK_LIFETIME,
    };
    Ok((Secret::new(token.access_token.trim()), lifetime))
}

#[async_trait]
impl TokenSource for AzureCliToken {
    async fn token(&self) -> Result<Secret> {
        let mut cached = self.cached.lock().await;
        if let Some((token, refresh_at)) = cached.as_ref()
            && Instant::now() < *refresh_at
        {
            return Ok(token.clone());
        }
        let (token, lifetime) = self.fetch().await?;
        let keep = lifetime.saturating_sub(REFRESH_MARGIN).max(Duration::from_secs(60));
        *cached = Some((token.clone(), Instant::now() + keep));
        Ok(token)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_old_and_new_az_output() {
        let (token, lifetime) = parse(
            br#"{"accessToken":"eyJ0eXAi.abc.def","expiresOn":"2026-12-05 13:00:00.000000","expires_on":1700003600,"tokenType":"Bearer"}"#,
            1_700_000_000,
        )
        .unwrap();
        assert_eq!(token.expose(), "eyJ0eXAi.abc.def");
        assert_eq!(lifetime, Duration::from_secs(3600));
        let (_, lifetime) = parse(br#"{"accessToken":"t","expires_on":"1700000600"}"#, 1_700_000_000).unwrap();
        assert_eq!(lifetime, Duration::from_secs(600));
        let (_, lifetime) = parse(br#"{"accessToken":"t","expiresOn":"2026-12-05 13:00:00"}"#, 0).unwrap();
        assert_eq!(lifetime, FALLBACK_LIFETIME, "no epoch: assume half an hour");
        assert!(parse(br#"{"accessToken":"  "}"#, 0).is_err());
        assert!(parse(b"not json", 0).is_err());
    }

    #[test]
    fn az_errors_say_what_to_do() {
        assert!(az_error("ERROR: Please run 'az login' to setup account.").contains("run `az login`"));
        assert_eq!(az_error("\nERROR: tenant not found\nmore"), "ERROR: tenant not found");
    }

    #[tokio::test]
    async fn a_missing_az_says_how_to_get_one() {
        let source = AzureCliToken::with_program("ronin-test-no-such-az", None);
        let err = source.token().await.unwrap_err().to_string();
        assert!(err.contains("needs the Azure CLI"), "{err}");
    }
}
