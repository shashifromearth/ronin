//! A small JSON-over-HTTP client shared by Ronin's integrations (trackers, SCM hosts, LLMs, chat).
//!
//! * Retries only what is safe and likely to succeed: 429, 502, 503, 504, a 403 that is really a
//!   rate limit (`x-ratelimit-remaining: 0`, as GitHub sends), connect errors and timeouts, with
//!   `Retry-After` / `x-ratelimit-reset` honoured up to `max_retry_wait_secs`. A longer wait is returned
//!   as a retryable error instead, so the scheduler and circuit breaker decide, not a sleeping task.
//! * Credentials live in a header marked sensitive and in the redactor; every error message that
//!   leaves this module is scrubbed.

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;

use reqwest::header::{AUTHORIZATION, HeaderMap, HeaderName, HeaderValue, RETRY_AFTER};
use reqwest::{Method, RequestBuilder, Response, StatusCode};
use ronin_core::secret::{Redactor, Secret};
use ronin_core::{Result, RoninError};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// Re-exported so integrations build URLs without depending on reqwest themselves.
pub use reqwest::Url;

/// Caps how much of an error body is read into a message.
const MAX_ERROR_BODY: usize = 2_000;
const USER_AGENT: &str = concat!("ronin/", env!("CARGO_PKG_VERSION"));

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct HttpConfig {
    pub timeout_secs: u64,
    pub max_retries: u32,
    /// The longest `Retry-After` Ronin waits in-process. Longer ones surface as retryable errors.
    pub max_retry_wait_secs: u64,
    /// First backoff when the server gives no `Retry-After`; doubles per attempt.
    pub backoff_ms: u64,
}

impl Default for HttpConfig {
    fn default() -> Self {
        Self {
            timeout_secs: 30,
            max_retries: 3,
            max_retry_wait_secs: 30,
            backoff_ms: 500,
        }
    }
}

/// Hands out a current bearer token, for credentials that expire (an Azure CLI sign-in lasts
/// about an hour). Implementations cache the token and refresh it before it runs out; the client
/// asks once per request.
#[async_trait]
pub trait TokenSource: Send + Sync {
    async fn token(&self) -> Result<Secret>;
}

pub enum Auth {
    None,
    Basic {
        user: String,
        password: Secret,
    },
    Bearer(Secret),
    /// The credential as-is in a named header, e.g. Anthropic's `x-api-key`.
    ApiKeyHeader {
        name: &'static str,
        key: Secret,
    },
    /// `Bearer` with a token fetched per request from a [`TokenSource`].
    BearerFrom(Arc<dyn TokenSource>),
}

impl Auth {
    fn header(&self) -> Result<Option<HeaderValue>> {
        let value = match self {
            Auth::None | Auth::BearerFrom(_) => return Ok(None),
            Auth::Basic { user, password } => {
                format!("Basic {}", base64(format!("{user}:{}", password.expose()).as_bytes()))
            }
            Auth::Bearer(token) => format!("Bearer {}", token.expose()),
            Auth::ApiKeyHeader { key, .. } => key.expose().to_string(),
        };
        let mut header = HeaderValue::from_str(&value)
            .map_err(|_| RoninError::Config("credential contains characters not allowed in a header".into()))?;
        header.set_sensitive(true);
        Ok(Some(header))
    }

    fn secret(&self) -> Option<&Secret> {
        match self {
            Auth::None | Auth::BearerFrom(_) => None,
            Auth::Basic { password, .. } => Some(password),
            Auth::Bearer(token) => Some(token),
            Auth::ApiKeyHeader { key, .. } => Some(key),
        }
    }

    fn header_name(&self) -> HeaderName {
        match self {
            Auth::ApiKeyHeader { name, .. } => HeaderName::from_static(name),
            _ => AUTHORIZATION,
        }
    }
}

/// Standard base64 (RFC 4648, padded), for Basic auth headers.
pub fn base64(input: &[u8]) -> String {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        let b = [chunk[0], *chunk.get(1).unwrap_or(&0), *chunk.get(2).unwrap_or(&0)];
        let n = (u32::from(b[0]) << 16) | (u32::from(b[1]) << 8) | u32::from(b[2]);
        for (i, shift) in [18, 12, 6, 0].into_iter().enumerate() {
            if i <= chunk.len() {
                out.push(char::from(ALPHABET[((n >> shift) & 63) as usize]));
            } else {
                out.push('=');
            }
        }
    }
    out
}

pub struct HttpClient {
    client: reqwest::Client,
    base: Url,
    provider: &'static str,
    redactor: Redactor,
    config: HttpConfig,
    tokens: Option<Arc<dyn TokenSource>>,
}

impl HttpClient {
    pub fn new(provider: &'static str, base_url: &str, auth: Auth, config: HttpConfig) -> Result<Self> {
        Self::with_headers(provider, base_url, auth, config, &[])
    }

    /// Like [`HttpClient::new`], with extra headers on every request (an API version, a media type).
    pub fn with_headers(
        provider: &'static str,
        base_url: &str,
        auth: Auth,
        config: HttpConfig,
        extra: &[(&'static str, &str)],
    ) -> Result<Self> {
        let mut base = Url::parse(base_url.trim())
            .map_err(|e| RoninError::Config(format!("{provider}: invalid base url `{base_url}`: {e}")))?;
        if !matches!(base.scheme(), "https" | "http") {
            return Err(RoninError::Config(format!(
                "{provider}: base url must be http(s), got `{base_url}`"
            )));
        }
        if base.scheme() == "http" && !is_loopback(&base) {
            tracing::warn!(
                provider,
                "credentials will be sent over plain http to {}",
                base.host_str().unwrap_or("")
            );
        }
        // A context path (`https://host/jira`) must survive `Url::join`.
        if !base.path().ends_with('/') {
            base.set_path(&format!("{}/", base.path()));
        }

        let mut headers = HeaderMap::new();
        headers.insert(reqwest::header::ACCEPT, HeaderValue::from_static("application/json"));
        for (name, value) in extra {
            let value = HeaderValue::from_str(value)
                .map_err(|_| RoninError::Config(format!("{provider}: invalid value for header `{name}`")))?;
            headers.insert(HeaderName::from_static(name), value);
        }
        if let Some(value) = auth.header()? {
            headers.insert(auth.header_name(), value);
        }
        let client = reqwest::Client::builder()
            .user_agent(USER_AGENT)
            .default_headers(headers)
            .timeout(Duration::from_secs(config.timeout_secs.max(1)))
            .build()
            .map_err(|e| RoninError::Config(format!("{provider}: http client: {e}")))?;

        let mut redactor = Redactor::new();
        if let Some(secret) = auth.secret() {
            redactor.add_secret(secret);
        }
        let tokens = match auth {
            Auth::BearerFrom(source) => Some(source),
            _ => None,
        };
        Ok(Self {
            client,
            base,
            provider,
            redactor,
            config,
            tokens,
        })
    }

    pub fn base(&self) -> &Url {
        &self.base
    }

    pub fn redactor(&self) -> &Redactor {
        &self.redactor
    }

    /// `path` is relative to the base url, without a leading slash: `rest/api/3/myself`.
    pub fn url(&self, path: &str) -> Result<Url> {
        self.base
            .join(path.trim_start_matches('/'))
            .map_err(|e| RoninError::invalid_input(format!("{}: bad path `{path}`: {e}", self.provider)))
    }

    pub async fn get<T: DeserializeOwned>(&self, path: &str, query: &[(&str, String)]) -> Result<T> {
        let url = self.url(path)?;
        self.json(Method::GET, || self.client.get(url.clone()).query(query))
            .await
    }

    pub async fn post<B: Serialize + ?Sized, T: DeserializeOwned>(&self, path: &str, body: &B) -> Result<T> {
        let url = self.url(path)?;
        self.json(Method::POST, || self.client.post(url.clone()).json(body))
            .await
    }

    /// POST to an absolute URL on the same host as the base (a GraphQL endpoint beside a REST
    /// base). Another host is refused: the credential header must not leave the configured host.
    pub async fn post_url<B: Serialize + ?Sized, T: DeserializeOwned>(&self, url: &Url, body: &B) -> Result<T> {
        if url.scheme() != self.base.scheme()
            || url.host_str() != self.base.host_str()
            || url.port() != self.base.port()
        {
            return Err(RoninError::Config(format!(
                "{}: refusing to send credentials to {}",
                self.provider,
                url.host_str().unwrap_or("")
            )));
        }
        self.json(Method::POST, || self.client.post(url.clone()).json(body))
            .await
    }

    async fn json<T: DeserializeOwned>(&self, method: Method, build: impl Fn() -> RequestBuilder) -> Result<T> {
        let response = self.send(&method, build).await?;
        let url = response.url().path().to_string();
        let bytes = response.bytes().await.map_err(|e| self.transport_error(&e))?;
        serde_json::from_slice(&bytes)
            .map_err(|e| RoninError::provider(self.provider, format!("{method} {url}: unexpected response shape: {e}")))
    }

    async fn send(&self, method: &Method, build: impl Fn() -> RequestBuilder) -> Result<Response> {
        let mut attempt = 0;
        loop {
            let started = std::time::Instant::now();
            let mut request = build();
            if let Some(tokens) = &self.tokens {
                let token = tokens.token().await?;
                let mut value = HeaderValue::from_str(&format!("Bearer {}", token.expose()))
                    .map_err(|_| RoninError::Config(format!("{}: token is not a valid header", self.provider)))?;
                value.set_sensitive(true);
                request = request.header(AUTHORIZATION, value);
            }
            let outcome = request.send().await;
            let wait = match outcome {
                Ok(response) if response.status().is_success() => {
                    tracing::debug!(
                        provider = self.provider,
                        %method,
                        path = response.url().path(),
                        status = response.status().as_u16(),
                        elapsed_ms = started.elapsed().as_millis() as u64,
                        "http"
                    );
                    return Ok(response);
                }
                Ok(response) => {
                    let status = response.status();
                    let retry_after = retry_after(&response);
                    let rate_limited = is_rate_limited(&response);
                    let mut error = self.status_error(method, response).await;
                    if rate_limited && let RoninError::Provider { retryable, .. } = &mut error {
                        *retryable = true;
                    }
                    if !(retryable_status(status) || rate_limited) || attempt >= self.config.max_retries {
                        return Err(error);
                    }
                    match retry_after {
                        Some(wait) if wait > Duration::from_secs(self.config.max_retry_wait_secs) => return Err(error),
                        Some(wait) => wait,
                        None => self.backoff(attempt),
                    }
                }
                Err(e) => {
                    let error = self.transport_error(&e);
                    if !(e.is_connect() || e.is_timeout()) || attempt >= self.config.max_retries {
                        return Err(error);
                    }
                    self.backoff(attempt)
                }
            };
            attempt += 1;
            tracing::warn!(provider = self.provider, %method, attempt, wait_ms = wait.as_millis() as u64, "retrying");
            tokio::time::sleep(wait).await;
        }
    }

    fn backoff(&self, attempt: u32) -> Duration {
        let ms = self.config.backoff_ms.saturating_mul(1 << attempt.min(16));
        Duration::from_millis(ms).min(Duration::from_secs(self.config.max_retry_wait_secs))
    }

    async fn status_error(&self, method: &Method, response: Response) -> RoninError {
        let status = response.status();
        let path = response.url().path().to_string();
        let body = response.text().await.unwrap_or_default();
        let detail = error_detail(&body);
        let hint = match status {
            StatusCode::UNAUTHORIZED => " (check the credentials)",
            StatusCode::FORBIDDEN => " (the account lacks permission)",
            _ => "",
        };
        let message = format!(
            "{method} {path}: {status}{hint}{}",
            if detail.is_empty() {
                String::new()
            } else {
                format!(": {detail}")
            }
        );
        RoninError::provider_status(self.provider, status.as_u16(), self.redactor.scrub(&message))
    }

    fn transport_error(&self, e: &reqwest::Error) -> RoninError {
        RoninError::Provider {
            provider: self.provider.into(),
            message: self.redactor.scrub(&e.to_string()),
            status: e.status().map(|s| s.as_u16()),
            retryable: e.is_connect() || e.is_timeout(),
        }
    }
}

fn retryable_status(status: StatusCode) -> bool {
    matches!(status.as_u16(), 429 | 502 | 503 | 504)
}

fn header<'a>(response: &'a Response, name: &str) -> Option<&'a str> {
    response.headers().get(name)?.to_str().ok().map(str::trim)
}

/// `Retry-After` in seconds, else GitHub-style `x-ratelimit-reset` (epoch seconds) on an exhausted
/// limit.
fn retry_after(response: &Response) -> Option<Duration> {
    if let Some(secs) = header(response, RETRY_AFTER.as_str()).and_then(|v| v.parse::<u64>().ok()) {
        return Some(Duration::from_secs(secs));
    }
    if is_rate_limited(response) {
        let reset = header(response, "x-ratelimit-reset")?.parse::<u64>().ok()?;
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_secs());
        return Some(Duration::from_secs(reset.saturating_sub(now).max(1)));
    }
    None
}

/// GitHub answers an exhausted primary rate limit with 403 (or 429) and `x-ratelimit-remaining: 0`.
fn is_rate_limited(response: &Response) -> bool {
    matches!(response.status().as_u16(), 403 | 429) && header(response, "x-ratelimit-remaining") == Some("0")
}

fn is_loopback(url: &Url) -> bool {
    matches!(url.host_str(), Some("localhost" | "127.0.0.1" | "[::1]" | "::1"))
}

/// The useful part of an error body: Jira's `errorMessages`/`errors`, a `message`, or the text.
fn error_detail(body: &str) -> String {
    let detail = match serde_json::from_str::<Value>(body) {
        Ok(json) => {
            let mut parts: Vec<String> = Vec::new();
            if let Some(messages) = json.get("errorMessages").and_then(Value::as_array) {
                parts.extend(messages.iter().filter_map(Value::as_str).map(str::to_string));
            }
            // GitHub: `{"message": "Validation Failed", "errors": [{"message": "…"}]}`.
            if let Some(errors) = json.get("errors").and_then(Value::as_array) {
                parts.extend(errors.iter().map(|e| match e.get("message").and_then(Value::as_str) {
                    Some(message) => message.to_string(),
                    None => e.as_str().map_or_else(|| e.to_string(), str::to_string),
                }));
            }
            if let Some(errors) = json.get("errors").and_then(Value::as_object) {
                parts.extend(
                    errors
                        .iter()
                        .map(|(k, v)| format!("{k}: {}", v.as_str().unwrap_or(&v.to_string()))),
                );
            }
            if let Some(message) = json.get("message").and_then(Value::as_str) {
                parts.push(message.to_string());
            }
            if parts.is_empty() {
                body.to_string()
            } else {
                parts.join("; ")
            }
        }
        Err(_) => body.split_whitespace().collect::<Vec<_>>().join(" "),
    };
    truncate(&detail, MAX_ERROR_BODY)
}

fn truncate(text: &str, max: usize) -> String {
    match text.char_indices().nth(max) {
        Some((i, _)) => format!("{}…", &text[..i]),
        None => text.to_string(),
    }
}

/// Is this the HTTP status `code`? For mapping a provider's 404 to `NotFound`.
pub fn is_status(error: &RoninError, code: u16) -> bool {
    matches!(error, RoninError::Provider { status: Some(s), .. } if *s == code)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn base64_matches_rfc4648() {
        for (input, want) in [
            ("", ""),
            ("f", "Zg=="),
            ("fo", "Zm8="),
            ("foo", "Zm9v"),
            ("foob", "Zm9vYg=="),
            ("fooba", "Zm9vYmE="),
            ("foobar", "Zm9vYmFy"),
        ] {
            assert_eq!(base64(input.as_bytes()), want);
        }
    }

    #[test]
    fn keeps_context_paths() {
        let client = HttpClient::new("jira", "https://example.com/jira", Auth::None, HttpConfig::default()).unwrap();
        assert_eq!(
            client.url("rest/api/2/myself").unwrap().as_str(),
            "https://example.com/jira/rest/api/2/myself"
        );
        assert!(HttpClient::new("jira", "ftp://example.com", Auth::None, HttpConfig::default()).is_err());
    }

    #[test]
    fn error_details_prefer_structured_messages() {
        let body =
            r#"{"errorMessages":["The value 'X' does not exist for the field 'project'."],"errors":{"jql":"bad"}}"#;
        assert_eq!(
            error_detail(body),
            "The value 'X' does not exist for the field 'project'.; jql: bad"
        );
        assert_eq!(
            error_detail("<html>\n  Bad   gateway </html>"),
            "<html> Bad gateway </html>"
        );
        assert_eq!(truncate("abcdef", 3), "abc…");
    }

    #[test]
    fn auth_header_is_sensitive() {
        let header = Auth::Bearer(Secret::new("pat-123456")).header().unwrap().unwrap();
        assert!(header.is_sensitive());
        assert!(!format!("{header:?}").contains("pat-123456"));
    }
}
