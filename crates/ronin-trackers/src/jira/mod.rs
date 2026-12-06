//! Jira Cloud (REST v3, ADF descriptions) and Jira Data Center / Server (REST v2, wiki markup).
//!
//! Read-only: search, fetch one issue (plus its remote links: PRs, commits, docs) and a health
//! check. Comments go out through `CommChannel::JiraComment` drafts, never from here.

pub mod jql;
mod map;

use std::collections::BTreeMap;
use std::sync::LazyLock;

use async_trait::async_trait;
use regex::Regex;
use ronin_core::secret::Secret;
use ronin_core::task::{Task, TaskQuery, TrackerKind};
use ronin_core::traits::tracker::IssueTracker;
use ronin_core::{Result, RoninError};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::http::{Auth, HttpClient, HttpConfig, is_status};
use map::{BASE_FIELDS, Mapper, RepoResolver};

pub(crate) use map::criteria_lines;
pub use map::{kind_of, link_kind, parse_time, priority_of, status_of};

const PROVIDER: &str = "jira";
/// Both Cloud and Data Center cap a search page at 100 issues.
const MAX_PAGE: u32 = 100;

static ISSUE_KEY: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[A-Za-z][A-Za-z0-9_]*-[0-9]+$").expect("valid regex"));

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum JiraDeployment {
    /// `*.atlassian.net`: REST v3, email + API token.
    #[default]
    Cloud,
    /// Self-hosted Data Center or Server: REST v2, a personal access token (or user + password).
    DataCenter,
}

/// Which repository a Jira issue's work happens in. Values use `RepoRef` syntax:
/// `github:acme/api`, `gitlab:group/repo`, `azure_repos:org/project/repo`, `acme/api`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct RepoMapping {
    /// A custom field holding the repository, e.g. `customfield_10050`. Checked first.
    pub field: Option<String>,
    /// Labels such as `repo:acme/api`. Checked second.
    pub label_prefix: Option<String>,
    /// Component name → repository. Checked third.
    pub components: BTreeMap<String, String>,
    /// Project key → repository. Checked fourth.
    pub projects: BTreeMap<String, String>,
    pub default: Option<String>,
}

impl Default for RepoMapping {
    fn default() -> Self {
        Self {
            field: None,
            label_prefix: Some("repo:".into()),
            components: BTreeMap::new(),
            projects: BTreeMap::new(),
            default: None,
        }
    }
}

/// Safe to log and to keep in `config.toml`: the token is passed separately, from the keyring.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct JiraConfig {
    /// `https://acme.atlassian.net`, or a Data Center url including any context path.
    pub base_url: String,
    pub deployment: JiraDeployment,
    /// Cloud: the account the API token belongs to. Data Center: unset for a bearer PAT, or a
    /// username for basic auth.
    pub email: Option<String>,
    /// Used when a query names no project.
    pub default_project: Option<String>,
    /// Bound applied when a query has no other restriction (Cloud rejects unbounded JQL).
    pub window_days: u32,
    /// A custom field with acceptance criteria, e.g. `customfield_10100`. Without it they are
    /// read from an "Acceptance Criteria" section of the description.
    pub acceptance_criteria_field: Option<String>,
    pub repos: RepoMapping,
    pub page_size: u32,
    /// Stop paging after this many issues even if fewer matched (exact status filters).
    pub max_scan: usize,
    pub http: HttpConfig,
}

impl Default for JiraConfig {
    fn default() -> Self {
        Self {
            base_url: String::new(),
            deployment: JiraDeployment::Cloud,
            email: None,
            default_project: None,
            window_days: jql::DEFAULT_WINDOW_DAYS,
            acceptance_criteria_field: None,
            repos: RepoMapping::default(),
            page_size: MAX_PAGE,
            max_scan: 1_000,
            http: HttpConfig::default(),
        }
    }
}

pub struct JiraTracker {
    http: HttpClient,
    config: JiraConfig,
    mapper: Mapper,
    fields: Vec<String>,
}

#[derive(Deserialize)]
struct CloudPage {
    #[serde(default)]
    issues: Vec<Value>,
    #[serde(default, rename = "nextPageToken")]
    next_page_token: Option<String>,
    #[serde(default, rename = "isLast")]
    is_last: Option<bool>,
}

#[derive(Deserialize)]
struct OffsetPage {
    #[serde(default)]
    issues: Vec<Value>,
    #[serde(default, rename = "startAt")]
    start_at: u64,
    #[serde(default)]
    total: u64,
}

enum Cursor {
    Token(Option<String>),
    Offset(u64),
}

impl JiraTracker {
    pub fn new(config: JiraConfig, token: Secret) -> Result<Self> {
        let auth = match (
            config.deployment,
            config.email.as_deref().map(str::trim).filter(|e| !e.is_empty()),
        ) {
            (_, Some(user)) => Auth::Basic {
                user: user.to_string(),
                password: token,
            },
            (JiraDeployment::DataCenter, None) => Auth::Bearer(token),
            (JiraDeployment::Cloud, None) => {
                return Err(RoninError::Config(
                    "jira cloud: set `email`, the account the API token belongs to".into(),
                ));
            }
        };
        if config.base_url.trim().is_empty() {
            return Err(RoninError::Config("jira: `base_url` is required".into()));
        }
        let http = HttpClient::new(PROVIDER, &config.base_url, auth, config.http.clone())?;
        let repos = RepoResolver::new(&config.repos)?;
        let ac_field = config.acceptance_criteria_field.clone().filter(|f| !f.is_empty());

        let mut fields: Vec<String> = BASE_FIELDS.iter().map(|f| (*f).to_string()).collect();
        fields.extend(ac_field.iter().cloned());
        fields.extend(repos.field().map(str::to_string));
        fields.dedup();

        let mapper = Mapper {
            base: http.base().clone(),
            repos,
            ac_field,
        };
        Ok(Self {
            http,
            config,
            mapper,
            fields,
        })
    }

    pub fn config(&self) -> &JiraConfig {
        &self.config
    }

    fn api(&self) -> &'static str {
        match self.config.deployment {
            JiraDeployment::Cloud => "rest/api/3",
            JiraDeployment::DataCenter => "rest/api/2",
        }
    }

    async fn search(&self, jql: &str, cursor: &Cursor, max: u32) -> Result<(Vec<Value>, Option<Cursor>)> {
        match cursor {
            // `/search/jql` replaced the offset-based `/search` on Cloud.
            Cursor::Token(token) => {
                let mut body = json!({ "jql": jql, "maxResults": max, "fields": self.fields });
                if let Some(token) = token {
                    body["nextPageToken"] = json!(token);
                }
                let page: CloudPage = self.http.post(&format!("{}/search/jql", self.api()), &body).await?;
                let next = match (page.is_last, page.next_page_token) {
                    (Some(true), _) | (_, None) => None,
                    (_, Some(token)) => Some(Cursor::Token(Some(token))),
                };
                Ok((page.issues, next))
            }
            Cursor::Offset(start) => {
                let body = json!({ "jql": jql, "startAt": start, "maxResults": max, "fields": self.fields });
                let page: OffsetPage = self.http.post(&format!("{}/search", self.api()), &body).await?;
                let seen = page.start_at + page.issues.len() as u64;
                let next = (!page.issues.is_empty() && seen < page.total).then_some(Cursor::Offset(seen));
                Ok((page.issues, next))
            }
        }
    }
}

/// Post-filters for what JQL could only approximate. A raw JQL query is taken as written.
fn keep(task: &Task, query: &TaskQuery) -> bool {
    if query.raw.as_deref().is_some_and(|r| !r.trim().is_empty()) {
        return true;
    }
    (query.statuses.is_empty() || query.statuses.contains(&task.status))
        && query.updated_since.is_none_or(|since| task.updated_at >= since)
}

#[async_trait]
impl IssueTracker for JiraTracker {
    fn kind(&self) -> TrackerKind {
        TrackerKind::Jira
    }

    async fn pull(&self, query: &TaskQuery) -> Result<Vec<Task>> {
        if query.limit == 0 {
            return Ok(Vec::new());
        }
        let jql = jql::build(
            query,
            self.config.default_project.as_deref(),
            self.config.window_days,
            ronin_core::time::now(),
        );
        let exact = query.statuses.is_empty() && query.updated_since.is_none();
        let page_size = self.config.page_size.clamp(1, MAX_PAGE);
        // Without post-filters, ask for no more than needed.
        let page_size = if exact {
            page_size.min(u32::try_from(query.limit).unwrap_or(u32::MAX))
        } else {
            page_size
        };
        tracing::debug!(%jql, "jira pull");

        let mut cursor = match self.config.deployment {
            JiraDeployment::Cloud => Cursor::Token(None),
            JiraDeployment::DataCenter => Cursor::Offset(0),
        };
        let mut tasks = Vec::new();
        let mut scanned = 0usize;
        loop {
            let (issues, next) = self.search(&jql, &cursor, page_size).await?;
            for issue in issues {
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
            match next {
                Some(_) if scanned >= self.config.max_scan => {
                    tracing::warn!(
                        scanned,
                        matched = tasks.len(),
                        "jira pull stopped at max_scan; narrow the query"
                    );
                    break;
                }
                Some(next) => cursor = next,
                None => break,
            }
        }
        Ok(tasks)
    }

    async fn get(&self, key: &str) -> Result<Task> {
        let key = key.trim();
        if !ISSUE_KEY.is_match(key) {
            return Err(RoninError::invalid_input(format!(
                "`{key}` is not a Jira issue key (PROJ-42)"
            )));
        }
        let key = key.to_ascii_uppercase();
        let query = [("fields", self.fields.join(","))];
        let issue: Value = self
            .http
            .get(&format!("{}/issue/{key}", self.api()), &query)
            .await
            .map_err(|e| {
                if is_status(&e, 404) {
                    RoninError::not_found("task", &key)
                } else {
                    e
                }
            })?;
        let mut task = self.mapper.task(issue)?;

        // Remote links are where PRs and commits show up; losing them degrades, not fails.
        match self
            .http
            .get::<Value>(&format!("{}/issue/{key}/remotelink", self.api()), &[])
            .await
        {
            Ok(links) => {
                for link in self.mapper.remote_links(&links) {
                    if !task.links.iter().any(|l| l.url == link.url) {
                        task.links.push(link);
                    }
                }
            }
            Err(e) => tracing::warn!(issue = %key, error = %e, "could not read remote links"),
        }
        Ok(task)
    }

    async fn health(&self) -> Result<()> {
        let _: Value = self.http.get(&format!("{}/myself", self.api()), &[]).await?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cloud_requires_an_email() {
        let config = JiraConfig {
            base_url: "https://acme.atlassian.net".into(),
            ..Default::default()
        };
        assert!(matches!(
            JiraTracker::new(config.clone(), Secret::new("t0ken-value")),
            Err(RoninError::Config(_))
        ));
        let dc = JiraConfig {
            deployment: JiraDeployment::DataCenter,
            ..config
        };
        assert!(JiraTracker::new(dc, Secret::new("t0ken-value")).is_ok());
    }

    #[test]
    fn bad_repo_mappings_fail_at_startup() {
        let mut config = JiraConfig {
            base_url: "https://acme.atlassian.net".into(),
            email: Some("bot@example.com".into()),
            ..Default::default()
        };
        config.repos.projects.insert("PROJ".into(), "not a repo".into());
        let Err(RoninError::Config(message)) = JiraTracker::new(config, Secret::new("t0ken-value")) else {
            panic!("expected a config error");
        };
        assert!(message.contains("repos.projects.PROJ"), "{message}");
    }

    #[test]
    fn config_round_trips_without_secrets() {
        let config = JiraConfig {
            base_url: "https://acme.atlassian.net".into(),
            ..Default::default()
        };
        let text = serde_json::to_string(&config).unwrap();
        assert!(!text.contains("token"));
        assert_eq!(serde_json::from_str::<JiraConfig>(&text).unwrap(), config);
        let partial: JiraConfig =
            serde_json::from_str(r#"{"base_url":"https://x","deployment":"data_center"}"#).unwrap();
        assert_eq!(
            (partial.deployment, partial.page_size),
            (JiraDeployment::DataCenter, 100)
        );
    }
}
