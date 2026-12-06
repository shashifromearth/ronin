//! Linear, over its GraphQL API.
//!
//! Read-only: page through `issues` with a filter, fetch one issue by identifier (`ENG-123`) and
//! a health check. A GraphQL `errors` array is an error even when the HTTP status is 200.
//!
//! Personal API keys (`lin_api_…`) are sent as the bare `Authorization` value; OAuth access
//! tokens as `Bearer`. The bare form bypasses the shared client's credential redaction, so this
//! module scrubs the key from every error itself.

mod filter;
mod map;

use std::sync::LazyLock;

use async_trait::async_trait;
use regex::Regex;
use ronin_core::secret::{Redactor, Secret};
use ronin_core::task::{Task, TaskQuery, TrackerKind};
use ronin_core::traits::tracker::IssueTracker;
use ronin_core::{Result, RoninError};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::http::{Auth, HttpClient, HttpConfig, Url};
use crate::jira::RepoMapping;
use crate::repos::Repos;
use map::{ISSUE_FIELDS, Mapper};

pub use filter::build as build_filter;
pub use map::{priority_of, status_of};

const PROVIDER: &str = "linear";
/// Linear caps a connection page at 250 nodes.
const MAX_PAGE: u32 = 250;

static IDENTIFIER: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[A-Za-z][A-Za-z0-9_]*-[0-9]+$").expect("valid regex"));
static UUID: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^[0-9a-fA-F]{8}-[0-9a-fA-F]{4}-[0-9a-fA-F]{4}-[0-9a-fA-F]{4}-[0-9a-fA-F]{12}$").expect("valid regex")
});

/// How the credential is presented.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LinearAuth {
    /// A personal API key when the value starts with `lin_api_`, otherwise an OAuth token.
    #[default]
    Auto,
    /// A personal API key: `Authorization: <key>`.
    ApiKey,
    /// An OAuth access token: `Authorization: Bearer <token>`.
    Bearer,
}

/// Safe to log and to keep in `config.toml`: the key is passed separately, from the keyring.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct LinearConfig {
    pub api_url: String,
    /// Team key (`ENG`) used when a query names none. Unset: every team the key can see.
    pub team: Option<String>,
    pub auth: LinearAuth,
    /// `label_prefix` reads labels, `components` maps Linear project names and `projects` maps
    /// team keys. `field` is unused: Linear has no custom fields.
    pub repos: RepoMapping,
    /// Issues per request, at most 250.
    pub page_size: u32,
    /// Stop paging after this many issues even if fewer matched (exact status filters).
    pub max_scan: usize,
    pub http: HttpConfig,
}

impl Default for LinearConfig {
    fn default() -> Self {
        Self {
            api_url: "https://api.linear.app/graphql".into(),
            team: None,
            auth: LinearAuth::Auto,
            repos: RepoMapping::default(),
            page_size: 50,
            max_scan: 1_000,
            http: HttpConfig::default(),
        }
    }
}

pub struct LinearTracker {
    http: HttpClient,
    endpoint: Url,
    redactor: Redactor,
    config: LinearConfig,
    mapper: Mapper,
}

#[derive(Deserialize)]
struct Response {
    #[serde(default)]
    data: Value,
    #[serde(default)]
    errors: Vec<Value>,
}

#[derive(Deserialize)]
struct Connection {
    #[serde(default)]
    nodes: Vec<Value>,
    #[serde(rename = "pageInfo")]
    page_info: PageInfo,
}

#[derive(Deserialize)]
struct PageInfo {
    #[serde(default, rename = "hasNextPage")]
    has_next_page: bool,
    #[serde(default, rename = "endCursor")]
    end_cursor: Option<String>,
}

const ISSUES_QUERY: &str = "query RoninIssues($filter: IssueFilter, $first: Int!, $after: String) {
  issues(filter: $filter, first: $first, after: $after, orderBy: updatedAt) {
    nodes { FIELDS }
    pageInfo { hasNextPage endCursor }
  }
}";
const ISSUE_QUERY: &str = "query RoninIssue($id: String!) { issue(id: $id) { FIELDS } }";
const VIEWER_QUERY: &str = "query RoninViewer { viewer { id } }";

/// An issue identifier (`ENG-123`, upper-cased) or a Linear UUID.
pub fn parse_key(key: &str) -> Option<String> {
    let key = key.trim();
    if UUID.is_match(key) {
        Some(key.to_ascii_lowercase())
    } else if IDENTIFIER.is_match(key) {
        Some(key.to_ascii_uppercase())
    } else {
        None
    }
}

fn is_not_found(message: &str, code: Option<&str>) -> bool {
    let m = message.to_ascii_lowercase();
    matches!(code, Some("ENTITY_NOT_FOUND" | "NOT_FOUND")) || m.contains("not found") || m.contains("could not find")
}

fn is_rate_limited(message: &str, code: Option<&str>) -> bool {
    code == Some("RATELIMITED") || message.to_ascii_lowercase().contains("rate limit")
}

impl LinearTracker {
    pub fn new(config: LinearConfig, api_key: Secret) -> Result<Self> {
        let key = api_key.expose().trim();
        if key.is_empty() {
            return Err(RoninError::Config("linear: empty API key".into()));
        }
        let endpoint = Url::parse(config.api_url.trim())
            .map_err(|e| RoninError::Config(format!("linear: invalid api_url `{}`: {e}", config.api_url)))?;
        let raw_key = match config.auth {
            LinearAuth::ApiKey => true,
            LinearAuth::Bearer => false,
            LinearAuth::Auto => key.starts_with("lin_api_"),
        };
        let redactor = Redactor::new().with_secret(&Secret::new(key));
        let http = if raw_key {
            HttpClient::with_headers(
                PROVIDER,
                endpoint.as_str(),
                Auth::None,
                config.http.clone(),
                &[("authorization", key)],
            )
        } else {
            HttpClient::new(
                PROVIDER,
                endpoint.as_str(),
                Auth::Bearer(Secret::new(key)),
                config.http.clone(),
            )
        }
        .map_err(|e| scrub(&redactor, e))?;
        let mapper = Mapper {
            repos: Repos::new("linear", &config.repos)?,
        };
        Ok(Self {
            http,
            endpoint,
            redactor,
            config,
            mapper,
        })
    }

    pub fn config(&self) -> &LinearConfig {
        &self.config
    }

    /// One GraphQL call. `key` names the issue being fetched, so "not found" errors become
    /// `RoninError::NotFound` for it.
    async fn graphql(&self, query: &str, variables: Value, key: Option<&str>) -> Result<Value> {
        let body = json!({ "query": query.replace("FIELDS", ISSUE_FIELDS), "variables": variables });
        let response: Response = self
            .http
            .post_url(&self.endpoint, &body)
            .await
            .map_err(|e| self.classify(e, key))?;
        if response.errors.is_empty() {
            return Ok(response.data);
        }
        let mut messages = Vec::new();
        let (mut not_found, mut rate_limited) = (false, false);
        for error in &response.errors {
            let message = error.get("message").and_then(Value::as_str).unwrap_or("unknown error");
            let code = error.pointer("/extensions/code").and_then(Value::as_str);
            not_found |= is_not_found(message, code);
            rate_limited |= is_rate_limited(message, code);
            messages.push(message.to_string());
        }
        if not_found && let Some(key) = key {
            return Err(RoninError::not_found("task", key));
        }
        Err(RoninError::Provider {
            provider: PROVIDER.into(),
            message: self.redactor.scrub(&format!("graphql: {}", messages.join("; "))),
            status: None,
            retryable: rate_limited,
        })
    }

    /// HTTP-level failures: Linear answers some GraphQL errors (bad input, rate limits) with a
    /// 400, which the shared client reports as a plain provider error.
    fn classify(&self, error: RoninError, key: Option<&str>) -> RoninError {
        let error = scrub(&self.redactor, error);
        match error {
            RoninError::Provider {
                status: Some(400),
                ref message,
                ..
            } if key.is_some() && is_not_found(message, None) => RoninError::not_found("task", key.unwrap_or_default()),
            RoninError::Provider {
                provider,
                message,
                status,
                retryable,
            } => {
                let retryable = retryable || is_rate_limited(&message, None);
                RoninError::Provider {
                    provider,
                    message,
                    status,
                    retryable,
                }
            }
            other => other,
        }
    }
}

/// Removes the key from an error the shared client could not redact (it never saw the key when
/// it was passed as a plain header).
fn scrub(redactor: &Redactor, error: RoninError) -> RoninError {
    match error {
        RoninError::Provider {
            provider,
            message,
            status,
            retryable,
        } => RoninError::Provider {
            provider,
            message: redactor.scrub(&message),
            status,
            retryable,
        },
        RoninError::Config(message) => RoninError::Config(redactor.scrub(&message)),
        RoninError::InvalidInput(message) => RoninError::InvalidInput(redactor.scrub(&message)),
        RoninError::Other(message) => RoninError::Other(redactor.scrub(&message)),
        other => other,
    }
}

fn keep(task: &Task, query: &TaskQuery) -> bool {
    if query.raw.as_deref().is_some_and(|r| !r.trim().is_empty()) {
        return true;
    }
    (query.statuses.is_empty() || query.statuses.contains(&task.status))
        && query.updated_since.is_none_or(|since| task.updated_at >= since)
}

#[async_trait]
impl IssueTracker for LinearTracker {
    fn kind(&self) -> TrackerKind {
        TrackerKind::Linear
    }

    async fn pull(&self, query: &TaskQuery) -> Result<Vec<Task>> {
        if query.limit == 0 {
            return Ok(Vec::new());
        }
        let filter = filter::build(query, self.config.team.as_deref())?;
        let exact = query.statuses.is_empty() || query.raw.as_deref().is_some_and(|r| !r.trim().is_empty());
        let page = self.config.page_size.clamp(1, MAX_PAGE);
        let first = if exact {
            page.min(u32::try_from(query.limit).unwrap_or(u32::MAX))
        } else {
            page
        };

        let mut tasks = Vec::new();
        let mut scanned = 0usize;
        let mut after: Option<String> = None;
        loop {
            let variables = json!({ "filter": filter, "first": first, "after": after });
            let data = self.graphql(ISSUES_QUERY, variables, None).await?;
            let connection: Connection = serde_json::from_value(data.get("issues").cloned().unwrap_or(Value::Null))
                .map_err(|e| RoninError::provider(PROVIDER, format!("unexpected issues response: {e}")))?;
            for issue in connection.nodes {
                scanned += 1;
                match self.mapper.task(issue) {
                    Ok(task) if keep(&task, query) => tasks.push(task),
                    Ok(_) => {}
                    Err(e) => tracing::warn!(error = %e, "skipping an issue Ronin could not read"),
                }
                if tasks.len() >= query.limit {
                    return Ok(tasks);
                }
            }
            match connection.page_info.end_cursor {
                Some(cursor) if connection.page_info.has_next_page => {
                    if scanned >= self.config.max_scan {
                        tracing::warn!(
                            scanned,
                            matched = tasks.len(),
                            "linear pull stopped at max_scan; narrow the query"
                        );
                        break;
                    }
                    after = Some(cursor);
                }
                _ => break,
            }
        }
        Ok(tasks)
    }

    async fn get(&self, key: &str) -> Result<Task> {
        let id = parse_key(key).ok_or_else(|| {
            RoninError::invalid_input(format!("`{}` is not a Linear issue identifier (ENG-123)", key.trim()))
        })?;
        let data = self.graphql(ISSUE_QUERY, json!({ "id": id }), Some(&id)).await?;
        match data.get("issue") {
            Some(issue) if !issue.is_null() => self.mapper.task(issue.clone()),
            _ => Err(RoninError::not_found("task", &id)),
        }
    }

    async fn health(&self) -> Result<()> {
        let data = self.graphql(VIEWER_QUERY, json!({}), None).await?;
        if data.pointer("/viewer/id").and_then(Value::as_str).is_none() {
            return Err(RoninError::provider(PROVIDER, "viewer query returned no user"));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_keys() {
        assert_eq!(parse_key("eng-123").as_deref(), Some("ENG-123"));
        assert_eq!(parse_key(" ENG2-7 ").as_deref(), Some("ENG2-7"));
        assert_eq!(
            parse_key("0B9C5D0E-1111-2222-3333-444455556666").as_deref(),
            Some("0b9c5d0e-1111-2222-3333-444455556666")
        );
        for bad in ["", "123", "ENG-", "ENG_123", "-1", "ENG-1-2", "ENG 1"] {
            assert_eq!(parse_key(bad), None, "{bad}");
        }
    }

    #[test]
    fn errors_are_classified() {
        assert!(is_not_found("Entity not found: Issue", None));
        assert!(is_not_found("whatever", Some("ENTITY_NOT_FOUND")));
        assert!(!is_not_found("Authentication required", Some("AUTHENTICATION_ERROR")));
        assert!(is_rate_limited("x", Some("RATELIMITED")));
    }

    #[test]
    fn config_defaults_and_validation() {
        let config = LinearConfig::default();
        assert_eq!(config.api_url, "https://api.linear.app/graphql");
        let text = serde_json::to_string(&config).unwrap();
        assert_eq!(serde_json::from_str::<LinearConfig>(&text).unwrap(), config);
        let partial: LinearConfig = serde_json::from_str(r#"{"team":"ENG","auth":"bearer"}"#).unwrap();
        assert_eq!(
            (partial.team.as_deref(), partial.auth),
            (Some("ENG"), LinearAuth::Bearer)
        );
        assert!(matches!(
            LinearTracker::new(LinearConfig::default(), Secret::new(" ")),
            Err(RoninError::Config(_))
        ));
        let bad = LinearConfig {
            api_url: "not a url".into(),
            ..Default::default()
        };
        assert!(LinearTracker::new(bad, Secret::new("lin_api_x")).is_err());
    }
}
