//! GitHub Issues on github.com and GitHub Enterprise Server (REST, `2022-11-28`).
//!
//! Read-only: list a repository's issues, search issues for free text, fetch one issue and a
//! health check. The issues endpoints also return pull requests; those are skipped.
//!
//! Paging uses `page`/`per_page` and stops at the first short page: the shared client returns
//! bodies, not `Link` headers, and for these endpoints the two are equivalent.

mod map;
mod trigger;

use async_trait::async_trait;
use chrono::SecondsFormat;
use ronin_core::repo::{RepoRef, ScmKind};
use ronin_core::secret::Secret;
use ronin_core::task::{Task, TaskQuery, TrackerKind};
use ronin_core::traits::tracker::IssueTracker;
use ronin_core::{Result, RoninError};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::http::{Auth, HttpClient, HttpConfig, is_status};

pub use map::{kind_of, repo_of, status_of};
pub use trigger::{GitHubTriggers, GitHubTriggersConfig};

const PROVIDER: &str = "github";
const API_VERSION: &str = "2022-11-28";
const MAX_PAGE: u32 = 100;
/// The search API never returns more than the first 1,000 results.
const MAX_SEARCH: usize = 1_000;

/// Safe to log and to keep in `config.toml`: the token is passed separately, from the keyring.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct GitHubIssuesConfig {
    /// REST base: `https://api.github.com`, or `https://<host>/api/v3` for Enterprise Server.
    pub api_url: String,
    /// `owner/name` repositories pulled when a query names none. With exactly one, bare `#17`
    /// keys refer to it.
    pub repos: Vec<String>,
    /// Issues per request, at most 100.
    pub page_size: u32,
    /// Stop paging a repository after this many items even if fewer matched (status filters,
    /// pull requests mixed into the listing).
    pub max_scan: usize,
    pub http: HttpConfig,
}

impl Default for GitHubIssuesConfig {
    fn default() -> Self {
        Self {
            api_url: "https://api.github.com".into(),
            repos: Vec::new(),
            page_size: MAX_PAGE,
            max_scan: 1_000,
            http: HttpConfig::default(),
        }
    }
}

pub struct GitHubIssuesTracker {
    http: HttpClient,
    config: GitHubIssuesConfig,
    repos: Vec<RepoRef>,
}

#[derive(Deserialize)]
struct SearchPage {
    #[serde(default)]
    total_count: u64,
    #[serde(default)]
    items: Vec<Value>,
}

#[derive(Deserialize)]
struct User {
    login: String,
}

fn valid_part(part: &str) -> bool {
    !part.is_empty()
        && part != "."
        && part != ".."
        && part
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
}

/// `owner/name` or `github:owner/name`. Anything that would not be a single GitHub repository
/// path is refused, so a key can never steer a request elsewhere on the API.
pub fn parse_repo(value: &str) -> Option<RepoRef> {
    let value = value.trim();
    let value = value.strip_prefix("github:").unwrap_or(value);
    let (owner, name) = value.split_once('/')?;
    (valid_part(owner) && valid_part(name)).then(|| RepoRef::new(ScmKind::GitHub, owner, name))
}

/// `owner/name#17`; `#17` and `17` when there is exactly one default repository.
pub fn parse_key(key: &str, default: Option<&RepoRef>) -> Option<(RepoRef, u64)> {
    let key = key.trim();
    let (repo, number) = match key.rsplit_once('#') {
        Some(("", number)) => (default?.clone(), number),
        Some((repo, number)) => (parse_repo(repo)?, number),
        None => (default?.clone(), key),
    };
    if number.is_empty() || !number.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let number = number.parse().ok().filter(|n| *n > 0)?;
    Some((repo, number))
}

/// The `state` parameter that covers every requested status; the exact filter runs after mapping.
fn state_param(query: &TaskQuery) -> &'static str {
    let open = query.statuses.iter().any(|s| !s.is_terminal());
    let closed = query.statuses.iter().any(|s| s.is_terminal());
    match (open, closed) {
        (true, false) => "open",
        (false, true) => "closed",
        _ => "all",
    }
}

/// A search string scoped to issues in the given repositories, unless it scopes itself.
pub fn search_query(raw: &str, repos: &[RepoRef]) -> String {
    let lower = raw.to_ascii_lowercase();
    let mut parts: Vec<String> = Vec::new();
    if !["is:issue", "is:pr", "is:pull-request", "type:issue", "type:pr"]
        .iter()
        .any(|q| lower.contains(q))
    {
        parts.push("is:issue".into());
    }
    if !["repo:", "org:", "user:"].iter().any(|q| lower.contains(q)) {
        parts.extend(repos.iter().map(|r| format!("repo:{}", r.slug())));
    }
    parts.push(raw.trim().to_string());
    parts.join(" ")
}

fn keep(task: &Task, query: &TaskQuery) -> bool {
    if query.raw.as_deref().is_some_and(|r| !r.trim().is_empty()) {
        return true;
    }
    (query.statuses.is_empty() || query.statuses.contains(&task.status))
        && query.updated_since.is_none_or(|since| task.updated_at >= since)
}

fn is_pull_request(item: &Value) -> bool {
    item.get("pull_request").is_some_and(|p| !p.is_null())
}

impl GitHubIssuesTracker {
    pub fn new(config: GitHubIssuesConfig, token: Secret) -> Result<Self> {
        if token.is_empty() {
            return Err(RoninError::Config("github issues: empty token".into()));
        }
        let repos = config
            .repos
            .iter()
            .map(|r| {
                parse_repo(r)
                    .ok_or_else(|| RoninError::Config(format!("github issues: `{r}` in `repos` is not `owner/name`")))
            })
            .collect::<Result<Vec<_>>>()?;
        let http = HttpClient::with_headers(
            PROVIDER,
            &config.api_url,
            Auth::Bearer(token),
            config.http.clone(),
            &[
                ("accept", "application/vnd.github+json"),
                ("x-github-api-version", API_VERSION),
            ],
        )?;
        Ok(Self { http, config, repos })
    }

    pub fn config(&self) -> &GitHubIssuesConfig {
        &self.config
    }

    fn default_repo(&self) -> Option<&RepoRef> {
        match self.repos.as_slice() {
            [only] => Some(only),
            _ => None,
        }
    }

    fn page_size(&self, query: &TaskQuery, exact: bool) -> u32 {
        let size = self.config.page_size.clamp(1, MAX_PAGE);
        if exact {
            size.min(u32::try_from(query.limit).unwrap_or(u32::MAX))
        } else {
            size
        }
    }

    fn targets(&self, query: &TaskQuery) -> Result<Vec<RepoRef>> {
        match query.project.as_deref().map(str::trim).filter(|p| !p.is_empty()) {
            Some(project) => parse_repo(project).map(|r| vec![r]).ok_or_else(|| {
                RoninError::invalid_input(format!("`{project}` is not a GitHub repository (owner/name)"))
            }),
            None => Ok(self.repos.clone()),
        }
    }

    /// `me` is the token's own login, which the issues endpoint does not understand.
    async fn assignee(&self, query: &TaskQuery) -> Result<Option<String>> {
        let Some(assignee) = query.assignee.as_deref().map(str::trim).filter(|a| !a.is_empty()) else {
            return Ok(None);
        };
        Ok(Some(match assignee.to_ascii_lowercase().as_str() {
            "me" | "@me" => self.http.get::<User>("user", &[]).await?.login,
            "unassigned" | "none" => "none".to_string(),
            "any" | "*" => "*".to_string(),
            _ => assignee.to_string(),
        }))
    }

    async fn list(&self, repo: &RepoRef, query: &TaskQuery, assignee: Option<&str>) -> Result<Vec<Task>> {
        let exact = query.statuses.is_empty();
        let per_page = self.page_size(query, exact);
        let mut params: Vec<(&str, String)> = vec![
            ("state", state_param(query).to_string()),
            ("sort", "updated".into()),
            ("direction", "desc".into()),
            ("per_page", per_page.to_string()),
        ];
        let labels: Vec<&str> = query
            .labels
            .iter()
            .map(|l| l.trim())
            .filter(|l| !l.is_empty())
            .collect();
        if !labels.is_empty() {
            params.push(("labels", labels.join(",")));
        }
        if let Some(assignee) = assignee {
            params.push(("assignee", assignee.to_string()));
        }
        if let Some(since) = query.updated_since {
            params.push(("since", since.to_rfc3339_opts(SecondsFormat::Secs, true)));
        }
        let path = format!("repos/{}/{}/issues", repo.owner, repo.name);

        let mut tasks = Vec::new();
        let mut scanned = 0usize;
        for page in 1u32.. {
            let mut params = params.clone();
            params.push(("page", page.to_string()));
            let items: Vec<Value> = self.http.get(&path, &params).await.map_err(|e| {
                if is_status(&e, 404) {
                    RoninError::not_found("repository", repo.slug())
                } else {
                    e
                }
            })?;
            let count = items.len();
            for item in items {
                scanned += 1;
                if is_pull_request(&item) {
                    continue;
                }
                match map::task(item, Some(repo)) {
                    Ok(task) if keep(&task, query) => tasks.push(task),
                    Ok(_) => {}
                    Err(e) => tracing::warn!(error = %e, "skipping an issue Ronin could not read"),
                }
                if tasks.len() >= query.limit {
                    return Ok(tasks);
                }
            }
            if count < per_page as usize {
                break;
            }
            if scanned >= self.config.max_scan {
                tracing::warn!(repo = %repo.slug(), scanned, "github issues pull stopped at max_scan; narrow the query");
                break;
            }
        }
        Ok(tasks)
    }

    async fn search(&self, raw: &str, repos: &[RepoRef], query: &TaskQuery) -> Result<Vec<Task>> {
        let q = search_query(raw, repos);
        if !q.contains("repo:") && !q.contains("org:") && !q.contains("user:") {
            return Err(RoninError::invalid_input(
                "github issues: no repository to search; set `repos` or add repo:owner/name to the query",
            ));
        }
        tracing::debug!(%q, "github issues search");
        let per_page = self.page_size(query, true);
        let mut tasks = Vec::new();
        let mut seen = 0usize;
        for page in 1u32.. {
            let params = [
                ("q", q.clone()),
                ("sort", "updated".to_string()),
                ("order", "desc".to_string()),
                ("per_page", per_page.to_string()),
                ("page", page.to_string()),
            ];
            let result: SearchPage = self.http.get("search/issues", &params).await?;
            let count = result.items.len();
            seen += count;
            for item in result.items {
                if is_pull_request(&item) {
                    continue;
                }
                match map::task(item, None) {
                    Ok(task) => tasks.push(task),
                    Err(e) => tracing::warn!(error = %e, "skipping an issue Ronin could not read"),
                }
                if tasks.len() >= query.limit {
                    return Ok(tasks);
                }
            }
            if count < per_page as usize || seen as u64 >= result.total_count || seen >= MAX_SEARCH {
                break;
            }
        }
        Ok(tasks)
    }
}

#[async_trait]
impl IssueTracker for GitHubIssuesTracker {
    fn kind(&self) -> TrackerKind {
        TrackerKind::GitHub
    }

    async fn pull(&self, query: &TaskQuery) -> Result<Vec<Task>> {
        if query.limit == 0 {
            return Ok(Vec::new());
        }
        let repos = self.targets(query)?;
        if let Some(raw) = query.raw.as_deref().map(str::trim).filter(|r| !r.is_empty()) {
            return self.search(raw, &repos, query).await;
        }
        if repos.is_empty() {
            return Err(RoninError::Config(
                "github issues: no repository; set `repos` or name one in the query".into(),
            ));
        }
        let assignee = self.assignee(query).await?;
        let mut tasks = Vec::new();
        for repo in &repos {
            tasks.extend(self.list(repo, query, assignee.as_deref()).await?);
        }
        if repos.len() > 1 {
            tasks.sort_by_key(|t| std::cmp::Reverse(t.updated_at));
            tasks.truncate(query.limit);
        }
        Ok(tasks)
    }

    async fn get(&self, key: &str) -> Result<Task> {
        let (repo, number) = parse_key(key, self.default_repo()).ok_or_else(|| {
            let hint = if self.default_repo().is_some() {
                "owner/name#17 or #17"
            } else {
                "owner/name#17"
            };
            RoninError::invalid_input(format!("`{}` is not a GitHub issue key ({hint})", key.trim()))
        })?;
        let key = format!("{}#{number}", repo.slug());
        let path = format!("repos/{}/{}/issues/{number}", repo.owner, repo.name);
        // 410: the issue was deleted or the repository has issues turned off.
        let item: Value = self.http.get(&path, &[]).await.map_err(|e| {
            if is_status(&e, 404) || is_status(&e, 410) {
                RoninError::not_found("task", &key)
            } else {
                e
            }
        })?;
        if is_pull_request(&item) {
            return Err(RoninError::not_found(
                "task",
                format!("{key} (a pull request, not an issue)"),
            ));
        }
        map::task(item, Some(&repo))
    }

    /// `/rate_limit` works for every token kind (user, app installation, fine-grained) and does
    /// not count against the limit.
    async fn health(&self) -> Result<()> {
        let _: Value = self.http.get("rate_limit", &[]).await?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_keys() {
        let only = parse_repo("acme/api").unwrap();
        let (repo, n) = parse_key("acme/web#17", None).unwrap();
        assert_eq!((repo.slug().as_str(), n), ("acme/web", 17));
        let (repo, n) = parse_key("github:acme/web#3", Some(&only)).unwrap();
        assert_eq!((repo.slug().as_str(), n), ("acme/web", 3));
        assert_eq!(
            parse_key("#17", Some(&only)).map(|(r, n)| (r.slug(), n)),
            Some(("acme/api".into(), 17))
        );
        assert_eq!(parse_key(" 17 ", Some(&only)).map(|(_, n)| n), Some(17));
        for bad in [
            "#17",
            "17",
            "acme#17",
            "acme/api#",
            "acme/api#x",
            "../..#1",
            "a/b/c#1",
            "acme/api#0",
        ] {
            assert!(parse_key(bad, None).is_none(), "{bad}");
        }
        assert!(parse_key("PROJ-1", Some(&only)).is_none());
    }

    #[test]
    fn search_queries_are_scoped() {
        let repos = [parse_repo("acme/api").unwrap(), parse_repo("acme/web").unwrap()];
        assert_eq!(
            search_query("crash in:title", &repos),
            "is:issue repo:acme/api repo:acme/web crash in:title"
        );
        assert_eq!(
            search_query("org:acme is:issue crash", &repos),
            "org:acme is:issue crash"
        );
    }

    #[test]
    fn state_covers_requested_statuses() {
        use ronin_core::task::TaskStatus;
        let q = |statuses: Vec<TaskStatus>| TaskQuery {
            statuses,
            ..Default::default()
        };
        assert_eq!(state_param(&q(vec![])), "all");
        assert_eq!(state_param(&q(vec![TaskStatus::Todo, TaskStatus::InProgress])), "open");
        assert_eq!(state_param(&q(vec![TaskStatus::Cancelled])), "closed");
        assert_eq!(state_param(&q(vec![TaskStatus::Todo, TaskStatus::Done])), "all");
    }

    #[test]
    fn validates_config() {
        let config = GitHubIssuesConfig {
            repos: vec!["acme/api".into(), "not a repo".into()],
            ..Default::default()
        };
        assert!(matches!(
            GitHubIssuesTracker::new(config, Secret::new("ghp_token")),
            Err(RoninError::Config(_))
        ));
        assert!(GitHubIssuesTracker::new(GitHubIssuesConfig::default(), Secret::new("")).is_err());
        let text = serde_json::to_string(&GitHubIssuesConfig::default()).unwrap();
        assert_eq!(
            serde_json::from_str::<GitHubIssuesConfig>(&text).unwrap(),
            GitHubIssuesConfig::default()
        );
    }
}
