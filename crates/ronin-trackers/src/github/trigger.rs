//! `GitHubTriggers`: labels and comments on GitHub issues and pull requests that ask for runs.
//!
//! Polled, so it works from a laptop behind NAT with no public URL and no webhook secret. Each
//! poll reads, per repository, the issue comments created since the last poll and the newest
//! issue events (labels added). It only reads; whether an event starts a run is decided by the
//! scheduler.

use async_trait::async_trait;
use chrono::{DateTime, SecondsFormat, Utc};
use ronin_core::repo::RepoRef;
use ronin_core::secret::Secret;
use ronin_core::task::TrackerKind;
use ronin_core::traits::trigger::{TriggerEvent, TriggerKind, TriggerSource};
use ronin_core::{Result, RoninError};
use serde::{Deserialize, Serialize};

use super::{API_VERSION, PROVIDER, parse_repo};
use crate::http::{Auth, HttpClient, HttpConfig};

const PER_PAGE: u32 = 100;
/// Comment bodies longer than this are cut: a command is in the first line.
const MAX_TEXT: usize = 4_000;

/// Safe to log and to keep in `config.toml`: the token is passed separately, from the keyring.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct GitHubTriggersConfig {
    /// REST base: `https://api.github.com`, or `https://<host>/api/v3` for Enterprise Server.
    pub api_url: String,
    /// `owner/name` repositories to watch. Empty: those of `[trackers.github]`.
    pub repos: Vec<String>,
    /// Pages of 100 read per repository and poll, for comments and for events each. A busy
    /// repository polled rarely may need more.
    pub max_pages: u32,
    pub http: HttpConfig,
}

impl Default for GitHubTriggersConfig {
    fn default() -> Self {
        Self {
            api_url: "https://api.github.com".into(),
            repos: Vec::new(),
            max_pages: 3,
            http: HttpConfig::default(),
        }
    }
}

pub struct GitHubTriggers {
    http: HttpClient,
    repos: Vec<RepoRef>,
    max_pages: u32,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct Login {
    login: String,
}

#[derive(Deserialize)]
struct Comment {
    id: u64,
    #[serde(default)]
    html_url: String,
    #[serde(default)]
    issue_url: String,
    #[serde(default)]
    user: Option<Login>,
    #[serde(default)]
    body: Option<String>,
    created_at: DateTime<Utc>,
    #[serde(default)]
    author_association: String,
}

#[derive(Deserialize)]
struct Label {
    #[serde(default)]
    name: String,
}

#[derive(Deserialize)]
struct EventIssue {
    number: u64,
    #[serde(default)]
    html_url: String,
    #[serde(default)]
    pull_request: Option<serde_json::Value>,
}

#[derive(Deserialize)]
struct IssueEvent {
    id: u64,
    #[serde(default)]
    event: String,
    #[serde(default)]
    actor: Option<Login>,
    #[serde(default)]
    label: Option<Label>,
    #[serde(default)]
    issue: Option<EventIssue>,
    created_at: DateTime<Utc>,
}

fn clip(text: &str) -> String {
    match text.char_indices().nth(MAX_TEXT) {
        Some((i, _)) => text[..i].to_string(),
        None => text.to_string(),
    }
}

/// `…/repos/acme/api/issues/17` → 17.
fn number_of(issue_url: &str) -> Option<u64> {
    issue_url.rsplit('/').next()?.parse().ok().filter(|n| *n > 0)
}

fn comment_event(repo: &RepoRef, c: Comment) -> Option<TriggerEvent> {
    let number = number_of(&c.issue_url)?;
    let actor = c.user.map(|u| u.login).filter(|l| !l.is_empty())?;
    Some(TriggerEvent {
        id: format!("github:{}/comment/{}", repo.slug(), c.id),
        kind: TriggerKind::Comment,
        repo: repo.clone(),
        number,
        is_pull_request: c.html_url.contains("/pull/"),
        actor,
        actor_has_access: matches!(c.author_association.as_str(), "OWNER" | "MEMBER" | "COLLABORATOR"),
        text: clip(c.body.as_deref().unwrap_or_default()),
        url: c.html_url,
        at: c.created_at,
    })
}

fn label_event(repo: &RepoRef, e: IssueEvent) -> Option<TriggerEvent> {
    if e.event != "labeled" {
        return None;
    }
    let issue = e.issue?;
    let label = e.label.map(|l| l.name).filter(|n| !n.is_empty())?;
    let actor = e.actor.map(|a| a.login).filter(|l| !l.is_empty())?;
    Some(TriggerEvent {
        id: format!("github:{}/event/{}", repo.slug(), e.id),
        kind: TriggerKind::Label,
        repo: repo.clone(),
        number: issue.number,
        is_pull_request: issue.pull_request.is_some_and(|p| !p.is_null()),
        actor,
        // Adding a label takes triage access to the repository.
        actor_has_access: true,
        text: label,
        url: issue.html_url,
        at: e.created_at,
    })
}

impl GitHubTriggers {
    pub fn new(config: GitHubTriggersConfig, token: Secret) -> Result<Self> {
        if token.is_empty() {
            return Err(RoninError::Config("github triggers: empty token".into()));
        }
        if config.repos.is_empty() {
            return Err(RoninError::Config(
                "github triggers: no repository to watch; set `repos` in [triggers.github] or [trackers.github]".into(),
            ));
        }
        let repos = config
            .repos
            .iter()
            .map(|r| {
                parse_repo(r)
                    .ok_or_else(|| RoninError::Config(format!("github triggers: `{r}` in `repos` is not `owner/name`")))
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
        Ok(Self {
            http,
            repos,
            max_pages: config.max_pages.max(1),
        })
    }

    pub fn repos(&self) -> &[RepoRef] {
        &self.repos
    }

    async fn comments(&self, repo: &RepoRef, since: DateTime<Utc>) -> Result<Vec<TriggerEvent>> {
        let path = format!("repos/{}/{}/issues/comments", repo.owner, repo.name);
        let mut out = Vec::new();
        for page in 1..=self.max_pages {
            // `since` filters on the last update; an edited old comment is dropped below, so
            // editing a comment never starts a run.
            let params = [
                ("since", since.to_rfc3339_opts(SecondsFormat::Secs, true)),
                ("sort", "created".to_string()),
                ("direction", "asc".to_string()),
                ("per_page", PER_PAGE.to_string()),
                ("page", page.to_string()),
            ];
            let items: Vec<Comment> = self.http.get(&path, &params).await?;
            let count = items.len();
            out.extend(
                items
                    .into_iter()
                    .filter(|c| c.created_at >= since)
                    .filter_map(|c| comment_event(repo, c)),
            );
            if count < PER_PAGE as usize {
                return Ok(out);
            }
        }
        tracing::warn!(repo = %repo.slug(), pages = self.max_pages, "github triggers: more comments than max_pages; some may be missed");
        Ok(out)
    }

    async fn labels(&self, repo: &RepoRef, since: DateTime<Utc>) -> Result<Vec<TriggerEvent>> {
        let path = format!("repos/{}/{}/issues/events", repo.owner, repo.name);
        let mut out = Vec::new();
        for page in 1..=self.max_pages {
            let params = [("per_page", PER_PAGE.to_string()), ("page", page.to_string())];
            let items: Vec<IssueEvent> = self.http.get(&path, &params).await?;
            let count = items.len();
            // Newest first: once an event is older than `since`, the rest are too.
            let mut older = false;
            for event in items {
                if event.created_at < since {
                    older = true;
                    continue;
                }
                out.extend(label_event(repo, event));
            }
            if older || count < PER_PAGE as usize {
                return Ok(out);
            }
        }
        tracing::warn!(repo = %repo.slug(), pages = self.max_pages, "github triggers: more events than max_pages; some may be missed");
        Ok(out)
    }
}

#[async_trait]
impl TriggerSource for GitHubTriggers {
    fn name(&self) -> &str {
        PROVIDER
    }

    fn tracker(&self) -> TrackerKind {
        TrackerKind::GitHub
    }

    /// One repository failing (renamed, token lost access) does not hide the others; the poll
    /// fails only when every repository did.
    async fn poll(&self, since: DateTime<Utc>) -> Result<Vec<TriggerEvent>> {
        let mut events = Vec::new();
        let mut last_error = None;
        let mut ok = 0usize;
        for repo in &self.repos {
            let read =
                async { Ok::<_, RoninError>((self.comments(repo, since).await?, self.labels(repo, since).await?)) };
            match read.await {
                Ok((comments, labels)) => {
                    ok += 1;
                    events.extend(comments);
                    events.extend(labels);
                }
                Err(e) => {
                    tracing::warn!(repo = %repo.slug(), error = %e, "github triggers: could not read the repository");
                    last_error = Some(e);
                }
            }
        }
        if ok == 0
            && let Some(e) = last_error
        {
            return Err(e);
        }
        events.sort_by(|a, b| a.at.cmp(&b.at).then_with(|| a.id.cmp(&b.id)));
        Ok(events)
    }

    async fn whoami(&self) -> Result<String> {
        Ok(self.http.get::<Login>("user", &[]).await?.login)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn numbers_from_issue_urls() {
        assert_eq!(number_of("https://api.github.com/repos/acme/api/issues/17"), Some(17));
        assert_eq!(number_of("https://api.github.com/repos/acme/api/issues/0"), None);
        assert_eq!(number_of(""), None);
    }

    #[test]
    fn needs_a_repository_and_a_token() {
        let config = GitHubTriggersConfig::default();
        assert!(GitHubTriggers::new(config.clone(), Secret::new("t")).is_err());
        let config = GitHubTriggersConfig {
            repos: vec!["acme/api".into()],
            ..config
        };
        assert!(GitHubTriggers::new(config.clone(), Secret::new("")).is_err());
        let bad = GitHubTriggersConfig {
            repos: vec!["../x".into()],
            ..config.clone()
        };
        assert!(GitHubTriggers::new(bad, Secret::new("t")).is_err());
        assert_eq!(GitHubTriggers::new(config, Secret::new("t")).unwrap().repos().len(), 1);
    }
}
