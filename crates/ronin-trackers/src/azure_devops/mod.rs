//! Azure DevOps Boards (Services and Server), REST `api-version` 7.1 by default.
//!
//! Read-only: a WIQL query for ids, then work items fetched in batches of up to 200, one work
//! item by id, and a health check. Descriptions are HTML and become text via [`crate::html`].

mod azure_cli;
mod map;
pub mod wiql;

use std::collections::HashMap;
use std::sync::Arc;

use async_trait::async_trait;
use ronin_core::secret::Secret;
use ronin_core::task::{Task, TaskQuery, TrackerKind};
use ronin_core::traits::tracker::IssueTracker;
use ronin_core::{Result, RoninError};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::http::{Auth, HttpClient, HttpConfig, is_status};
use crate::jira::RepoMapping;
use crate::repos::Repos;
use map::Mapper;

pub use azure_cli::{AZURE_DEVOPS_RESOURCE, AzureCliToken};
pub use map::{kind_of, priority_of, status_of, tags};

const PROVIDER: &str = "azure_devops";
/// `workitemsbatch` accepts at most 200 ids per call.
const MAX_BATCH: u32 = 200;
/// WIQL refuses to return more than 20,000 ids.
const MAX_WIQL: usize = 20_000;
const DEFAULT_AC_FIELD: &str = "Microsoft.VSTS.Common.AcceptanceCriteria";

/// How Ronin signs in to Azure DevOps.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AzureAuth {
    /// A personal access token: the secret `azure_devops_pat`.
    #[default]
    Pat,
    /// Your Azure CLI sign-in (`az login`), with company SSO: nothing to create or paste.
    AzureCli,
}

/// Safe to log and to keep in `config.toml`: the PAT is passed separately, from the keyring.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct AzureDevOpsConfig {
    /// `https://dev.azure.com/{org}`, or an on-prem collection such as
    /// `https://tfs.example.com/tfs/DefaultCollection`.
    pub org_url: String,
    /// The team project queries run in, unless a query names another.
    pub project: String,
    /// `pat` (default) or `azure_cli`.
    pub auth: AzureAuth,
    /// The Microsoft Entra tenant for `azure_cli`, when your account is in several.
    pub tenant: Option<String>,
    /// Azure DevOps Server 2020 needs `6.0`; Services and Server 2022+ take `7.1`.
    pub api_version: String,
    /// An HTML field with acceptance criteria. Falls back to an "Acceptance Criteria" section
    /// of the description when unset or empty on an item.
    pub acceptance_criteria_field: Option<String>,
    /// `field` is a work item field reference name (`Custom.Repository`), `label_prefix` a tag
    /// prefix, `components` maps area paths (the most specific match wins) and `projects` maps
    /// team projects.
    pub repos: RepoMapping,
    /// Work items per batch request, at most 200.
    pub page_size: u32,
    /// Stop after this many work items even if fewer matched (exact status filters).
    pub max_scan: usize,
    pub http: HttpConfig,
}

impl Default for AzureDevOpsConfig {
    fn default() -> Self {
        Self {
            org_url: String::new(),
            project: String::new(),
            auth: AzureAuth::Pat,
            tenant: None,
            api_version: "7.1".into(),
            acceptance_criteria_field: Some(DEFAULT_AC_FIELD.into()),
            repos: RepoMapping::default(),
            page_size: MAX_BATCH,
            max_scan: 1_000,
            http: HttpConfig::default(),
        }
    }
}

pub struct AzureDevOpsTracker {
    http: HttpClient,
    config: AzureDevOpsConfig,
    mapper: Mapper,
}

#[derive(Deserialize)]
struct WorkItemRef {
    id: u64,
}

#[derive(Deserialize)]
struct WorkItemRelation {
    #[serde(default)]
    target: Option<WorkItemRef>,
}

#[derive(Deserialize)]
struct WiqlResult {
    #[serde(default, rename = "workItems")]
    work_items: Vec<WorkItemRef>,
    /// Link queries (`FROM WorkItemLinks`) answer with relations instead.
    #[serde(default, rename = "workItemRelations")]
    relations: Vec<WorkItemRelation>,
}

#[derive(Deserialize)]
struct Batch {
    #[serde(default)]
    value: Vec<Value>,
}

/// Percent-encodes one path segment (project names often contain spaces).
pub(crate) fn encode_segment(segment: &str) -> String {
    let mut out = String::with_capacity(segment.len());
    for b in segment.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'~') {
            out.push(char::from(b));
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

/// A work item id: `4711`, `#4711`, or `AB#4711` (the GitHub-to-Boards mention syntax).
pub fn parse_id(key: &str) -> Option<u64> {
    let key = key.trim();
    let digits = key
        .strip_prefix("AB#")
        .or_else(|| key.strip_prefix("ab#"))
        .or_else(|| key.strip_prefix('#'))
        .unwrap_or(key);
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    digits.parse().ok().filter(|id| *id > 0)
}

impl AzureDevOpsTracker {
    pub fn new(config: AzureDevOpsConfig, pat: Secret) -> Result<Self> {
        if pat.is_empty() {
            return Err(RoninError::Config("azure devops: empty personal access token".into()));
        }
        // PATs go in the password half of Basic auth; the user name is ignored.
        let auth = Auth::Basic {
            user: String::new(),
            password: pat,
        };
        Self::build(config, auth)
    }

    /// Signs in with bearer tokens from `tokens`, asked per request: for `auth = "azure_cli"`, an
    /// [`AzureCliToken`], which refreshes the Azure CLI's token as it expires.
    pub fn with_token_source(config: AzureDevOpsConfig, tokens: Arc<dyn crate::http::TokenSource>) -> Result<Self> {
        Self::build(config, Auth::BearerFrom(tokens))
    }

    fn build(config: AzureDevOpsConfig, auth: Auth) -> Result<Self> {
        if config.org_url.trim().is_empty() {
            return Err(RoninError::Config("azure devops: `org_url` is required".into()));
        }
        if config.project.trim().is_empty() {
            return Err(RoninError::Config("azure devops: `project` is required".into()));
        }
        let version = config.api_version.trim();
        if version.is_empty()
            || !version
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-'))
        {
            return Err(RoninError::Config(format!(
                "azure devops: invalid `api_version` `{version}`"
            )));
        }
        let http = HttpClient::new(PROVIDER, &config.org_url, auth, config.http.clone())?;
        let mapper = Mapper {
            org: http.base().to_string(),
            project: config.project.trim().to_string(),
            repos: Repos::new("azure devops", &config.repos)?,
            ac_field: config
                .acceptance_criteria_field
                .clone()
                .filter(|f| !f.trim().is_empty()),
        };
        Ok(Self { http, config, mapper })
    }

    pub fn config(&self) -> &AzureDevOpsConfig {
        &self.config
    }

    fn version(&self) -> &str {
        self.config.api_version.trim()
    }

    async fn query_ids(&self, wiql: &str, top: usize) -> Result<Vec<u64>> {
        let path = format!(
            "{}/_apis/wit/wiql?$top={top}&timePrecision=true&api-version={}",
            encode_segment(&self.mapper.project),
            self.version()
        );
        let result: WiqlResult = self.http.post(&path, &json!({ "query": wiql })).await?;
        let mut ids: Vec<u64> = result.work_items.iter().map(|w| w.id).collect();
        ids.extend(result.relations.iter().filter_map(|r| r.target.as_ref().map(|t| t.id)));
        let mut seen = std::collections::HashSet::new();
        ids.retain(|id| seen.insert(*id));
        ids.truncate(top);
        Ok(ids)
    }

    /// One batch, in the order of `ids` (WIQL's order). Items deleted or hidden since the query
    /// ran are omitted rather than failing the batch.
    async fn fetch(&self, ids: &[u64]) -> Result<Vec<Value>> {
        let body = json!({ "ids": ids, "$expand": "All", "errorPolicy": "Omit" });
        let path = format!("_apis/wit/workitemsbatch?api-version={}", self.version());
        let batch: Batch = self.http.post(&path, &body).await?;
        let mut by_id: HashMap<u64, Value> = batch
            .value
            .into_iter()
            .filter_map(|item| Some((item.get("id")?.as_u64()?, item)))
            .collect();
        Ok(ids.iter().filter_map(|id| by_id.remove(id)).collect())
    }
}

/// Post-filter for statuses, which WIQL can only approximate. Raw WIQL is taken as written.
fn keep(task: &Task, query: &TaskQuery) -> bool {
    if query.raw.as_deref().is_some_and(|r| !r.trim().is_empty()) {
        return true;
    }
    (query.statuses.is_empty() || query.statuses.contains(&task.status))
        && query.updated_since.is_none_or(|since| task.updated_at >= since)
}

#[async_trait]
impl IssueTracker for AzureDevOpsTracker {
    fn kind(&self) -> TrackerKind {
        TrackerKind::AzureDevOps
    }

    async fn pull(&self, query: &TaskQuery) -> Result<Vec<Task>> {
        if query.limit == 0 {
            return Ok(Vec::new());
        }
        let wiql = wiql::build(query, &self.mapper.project);
        let raw = query.raw.as_deref().is_some_and(|r| !r.trim().is_empty());
        // With `timePrecision=true` only the status filter is approximate.
        let exact = raw || query.statuses.is_empty();
        let top = if exact {
            query.limit
        } else {
            self.config.max_scan.max(query.limit)
        };
        tracing::debug!(%wiql, "azure devops pull");
        let ids = self.query_ids(&wiql, top.clamp(1, MAX_WIQL)).await?;

        let batch = self.config.page_size.clamp(1, MAX_BATCH) as usize;
        let mut tasks = Vec::new();
        for chunk in ids.chunks(batch) {
            for item in self.fetch(chunk).await? {
                match self.mapper.task(item) {
                    Ok(task) if keep(&task, query) => tasks.push(task),
                    Ok(_) => {}
                    Err(e) => tracing::warn!(error = %e, "skipping a work item Ronin could not read"),
                }
                if tasks.len() >= query.limit {
                    return Ok(tasks);
                }
            }
        }
        Ok(tasks)
    }

    async fn get(&self, key: &str) -> Result<Task> {
        let id = parse_id(key).ok_or_else(|| {
            RoninError::invalid_input(format!("`{}` is not an Azure DevOps work item id (4711)", key.trim()))
        })?;
        let query = [
            ("$expand", "All".to_string()),
            ("api-version", self.version().to_string()),
        ];
        let item: Value = self
            .http
            .get(&format!("_apis/wit/workitems/{id}"), &query)
            .await
            .map_err(|e| {
                if is_status(&e, 404) {
                    RoninError::not_found("task", id)
                } else {
                    e
                }
            })?;
        self.mapper.task(item)
    }

    async fn health(&self) -> Result<()> {
        let path = format!("_apis/projects/{}", encode_segment(&self.mapper.project));
        let _: Value = self
            .http
            .get(&path, &[("api-version", self.version().to_string())])
            .await
            .map_err(|e| {
                if is_status(&e, 404) {
                    RoninError::not_found("project", &self.mapper.project)
                } else {
                    e
                }
            })?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config() -> AzureDevOpsConfig {
        AzureDevOpsConfig {
            org_url: "https://dev.azure.com/acme".into(),
            project: "Fabrikam".into(),
            ..Default::default()
        }
    }

    #[test]
    fn parses_work_item_ids() {
        assert_eq!(parse_id("4711"), Some(4711));
        assert_eq!(parse_id(" #4711 "), Some(4711));
        assert_eq!(parse_id("AB#4711"), Some(4711));
        for bad in [
            "",
            "#",
            "0",
            "-1",
            "47 11",
            "PROJ-1",
            "4711/../1",
            "99999999999999999999999",
        ] {
            assert_eq!(parse_id(bad), None, "{bad}");
        }
    }

    #[test]
    fn encodes_project_segments() {
        assert_eq!(encode_segment("Fabrikam Fiber"), "Fabrikam%20Fiber");
        assert_eq!(encode_segment("a/b?c#d"), "a%2Fb%3Fc%23d");
    }

    #[test]
    fn validates_config() {
        assert!(AzureDevOpsTracker::new(config(), Secret::new("pat-value-123")).is_ok());
        for broken in [
            AzureDevOpsConfig {
                project: " ".into(),
                ..config()
            },
            AzureDevOpsConfig {
                org_url: String::new(),
                ..config()
            },
            AzureDevOpsConfig {
                api_version: "7.1&x=y".into(),
                ..config()
            },
        ] {
            assert!(matches!(
                AzureDevOpsTracker::new(broken, Secret::new("pat-value-123")),
                Err(RoninError::Config(_))
            ));
        }
        assert!(AzureDevOpsTracker::new(config(), Secret::new("")).is_err());
    }

    #[test]
    fn config_round_trips_without_secrets() {
        let text = serde_json::to_string(&config()).unwrap();
        let value: Value = serde_json::from_str(&text).unwrap();
        let keys: Vec<&String> = value.as_object().unwrap().keys().collect();
        assert!(
            keys.iter()
                .all(|k| !["pat", "token", "password", "secret"].iter().any(|s| k.contains(s))),
            "no field holds a credential: {keys:?}"
        );
        assert_eq!(value["auth"], "pat", "only the sign-in mode's name");
        assert_eq!(serde_json::from_str::<AzureDevOpsConfig>(&text).unwrap(), config());
        let partial: AzureDevOpsConfig =
            serde_json::from_str(r#"{"org_url":"https://dev.azure.com/acme","project":"P"}"#).unwrap();
        assert_eq!((partial.api_version.as_str(), partial.page_size), ("7.1", 200));
        assert_eq!(partial.acceptance_criteria_field.as_deref(), Some(DEFAULT_AC_FIELD));
    }
}
