//! `GitHubScm`: [`LocalGit`] for worktrees, commits and pushes, plus GitHub's API for pull requests.
//!
//! * Every PR is opened with `draft: true`. A repository that cannot hold drafts gets an error,
//!   never a ready PR. Opening is idempotent: an open PR for the same head branch is returned.
//! * Promotion ([`ScmProvider::mark_ready`]) needs a *human* [`Approval`], and uses the GraphQL
//!   mutation, the only API that can take a PR out of draft.
//! * Live state is read from the host, not remembered: checks (check runs plus commit statuses)
//!   and reviews (each reviewer's latest decisive review) are fetched with the PR.
//! * The token reaches git only as a header scoped to the GitHub host (see [`crate::git`]), and
//!   the API only through [`HttpClient`]'s sensitive header. Both redact it from errors.
//!
//! Works with github.com and GitHub Enterprise Server (`https://<host>/api/v3`).

use std::collections::{BTreeMap, BTreeSet};

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use ronin_core::policy::Approval;
use ronin_core::repo::{RepoRef, ScmKind};
use ronin_core::secret::Secret;
use ronin_core::traits::scm::{
    ChecksState, CommitId, CommitSpec, DiffStat, FileChurn, PrRequest, PrState, PullRequest, ReviewState, ScmProvider,
    Worktree,
};
use ronin_core::{Result, RoninError};
use ronin_http::{Auth, HttpClient, HttpConfig, Url, is_status};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::local::LocalGit;

/// GitHub rejects bodies over 65,536 characters.
const MAX_BODY_CHARS: usize = 60_000;
const API_VERSION: &str = "2022-11-28";

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct GitHubConfig {
    /// REST base: `https://api.github.com`, or `https://<host>/api/v3` for Enterprise Server.
    pub api_url: String,
    pub http: HttpConfig,
    /// PRs fetched in full (checks, reviews) per `find_pull_requests`.
    pub max_found: usize,
}

impl Default for GitHubConfig {
    fn default() -> Self {
        Self {
            api_url: "https://api.github.com".into(),
            http: HttpConfig::default(),
            max_found: 10,
        }
    }
}

pub struct GitHubScm {
    api: HttpClient,
    graphql: Url,
    /// `https://github.com` or the Enterprise host: for clone URLs and the git auth scope.
    web: String,
    git: LocalGit,
    max_found: usize,
}

/// The web origin and GraphQL endpoint that go with a REST base.
fn endpoints(api_url: &str) -> Result<(String, Url)> {
    let api = Url::parse(api_url.trim()).map_err(|e| RoninError::Config(format!("github: invalid api_url: {e}")))?;
    let host = api
        .host_str()
        .ok_or_else(|| RoninError::Config("github: api_url has no host".into()))?;
    let origin = match api.port() {
        Some(port) => format!("{}://{host}:{port}", api.scheme()),
        None => format!("{}://{host}", api.scheme()),
    };
    if host == "api.github.com" {
        let graphql = Url::parse("https://api.github.com/graphql").expect("static url");
        return Ok(("https://github.com".into(), graphql));
    }
    let path = api.path().trim_end_matches('/');
    let graphql_path = match path.strip_suffix("/v3") {
        Some(prefix) => format!("{prefix}/graphql"),
        None => format!("{path}/graphql"),
    };
    let graphql = Url::parse(&format!("{origin}{graphql_path}"))
        .map_err(|e| RoninError::Config(format!("github: graphql url: {e}")))?;
    Ok((origin, graphql))
}

impl GitHubScm {
    /// `git` does the local half; it is given the token for HTTPS pushes to the GitHub host only.
    pub fn new(config: GitHubConfig, token: Secret, git: LocalGit) -> Result<Self> {
        if token.is_empty() {
            return Err(RoninError::Config("github: empty token".into()));
        }
        let (web, graphql) = endpoints(&config.api_url)?;
        let api = HttpClient::with_headers(
            "github",
            &config.api_url,
            Auth::Bearer(token.clone()),
            config.http,
            &[
                ("accept", "application/vnd.github+json"),
                ("x-github-api-version", API_VERSION),
            ],
        )?;
        let git = git.with_http_auth(&format!("{web}/"), "x-access-token", &token);
        Ok(Self {
            api,
            graphql,
            web,
            git,
            max_found: config.max_found.max(1),
        })
    }

    fn check_repo(repo: &RepoRef) -> Result<()> {
        if repo.provider == ScmKind::GitHub {
            Ok(())
        } else {
            Err(RoninError::invalid_input(format!("{repo} is not a GitHub repository")))
        }
    }

    /// The repo, with a clone URL on this host unless it names one or a local checkout.
    fn with_clone_url(&self, repo: &RepoRef) -> RepoRef {
        let mut repo = repo.clone();
        if repo.clone_url.is_none() && repo.local_path.is_none() {
            repo.clone_url = Some(format!("{}/{}.git", self.web, repo.slug()));
        }
        repo
    }

    fn path(repo: &RepoRef, rest: &str) -> String {
        format!("repos/{}/{}/{rest}", repo.owner, repo.name)
    }

    async fn pull(&self, repo: &RepoRef, number: u64) -> Result<GhPull> {
        self.api
            .get(&Self::path(repo, &format!("pulls/{number}")), &[])
            .await
            .map_err(|e| {
                if is_status(&e, 404) {
                    RoninError::not_found("pull request", format!("{repo}#{number}"))
                } else {
                    e
                }
            })
    }

    async fn checks(&self, repo: &RepoRef, sha: &str) -> ChecksState {
        let runs_path = Self::path(repo, &format!("commits/{sha}/check-runs"));
        let status_path = Self::path(repo, &format!("commits/{sha}/status"));
        let per_page = [("per_page", "100".to_string())];
        let (runs, status) = tokio::join!(
            self.api.get::<GhCheckRuns>(&runs_path, &per_page),
            self.api.get::<GhCombinedStatus>(&status_path, &[])
        );
        let runs = runs.unwrap_or_else(|e| {
            tracing::warn!(%repo, error = %e, "check runs unavailable");
            GhCheckRuns::default()
        });
        let status = status.unwrap_or_else(|e| {
            tracing::warn!(%repo, error = %e, "commit statuses unavailable");
            GhCombinedStatus::default()
        });
        checks_state(&runs, &status)
    }

    async fn review(&self, repo: &RepoRef, pull: &GhPull) -> ReviewState {
        let reviews = self
            .api
            .get::<Vec<GhReview>>(
                &Self::path(repo, &format!("pulls/{}/reviews", pull.number)),
                &[("per_page", "100".into())],
            )
            .await
            .unwrap_or_else(|e| {
                tracing::warn!(%repo, error = %e, "reviews unavailable");
                Vec::new()
            });
        review_state(&reviews, !pull.requested_reviewers.is_empty())
    }

    /// The PR as Ronin models it, with live checks and review state.
    async fn enrich(&self, repo: &RepoRef, pull: GhPull) -> PullRequest {
        let (checks, review) = tokio::join!(self.checks(repo, &pull.head.sha), self.review(repo, &pull));
        pull.into_pull_request(repo, checks, review)
    }

    async fn open_for_head(&self, repo: &RepoRef, head: &str) -> Result<Option<GhPull>> {
        let query = [
            ("head", format!("{}:{head}", repo.owner)),
            ("state", "open".into()),
            ("per_page", "5".into()),
        ];
        let open: Vec<GhPull> = self.api.get(&Self::path(repo, "pulls"), &query).await?;
        Ok(open.into_iter().next())
    }
}

#[derive(Debug, Deserialize)]
struct GhRef {
    #[serde(rename = "ref")]
    name: String,
    sha: String,
}

#[derive(Debug, Deserialize)]
struct GhUser {
    login: String,
}

#[derive(Debug, Deserialize)]
struct GhPull {
    number: u64,
    node_id: String,
    html_url: String,
    title: String,
    #[serde(default)]
    body: Option<String>,
    state: String,
    #[serde(default)]
    draft: bool,
    head: GhRef,
    base: GhRef,
    #[serde(default)]
    user: Option<GhUser>,
    created_at: DateTime<Utc>,
    updated_at: DateTime<Utc>,
    #[serde(default)]
    merged_at: Option<DateTime<Utc>>,
    #[serde(default)]
    requested_reviewers: Vec<GhUser>,
}

impl GhPull {
    fn pr_state(&self) -> PrState {
        match (self.state.as_str(), self.draft, self.merged_at.is_some()) {
            ("open", true, _) => PrState::Draft,
            ("open", false, _) => PrState::Open,
            (_, _, true) => PrState::Merged,
            _ => PrState::Closed,
        }
    }

    fn into_pull_request(self, repo: &RepoRef, checks: ChecksState, review: ReviewState) -> PullRequest {
        PullRequest {
            repo: repo.clone(),
            number: self.number,
            state: self.pr_state(),
            url: self.html_url,
            title: self.title,
            body: self.body.unwrap_or_default(),
            head: self.head.name,
            base: self.base.name,
            checks,
            review,
            author: self.user.map(|u| u.login),
            created_at: self.created_at,
            updated_at: self.updated_at,
            merged_at: self.merged_at,
        }
    }
}

#[derive(Debug, Default, Deserialize)]
struct GhCheckRuns {
    #[serde(default)]
    check_runs: Vec<GhCheckRun>,
}

#[derive(Debug, Deserialize)]
struct GhCheckRun {
    status: String,
    #[serde(default)]
    conclusion: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
struct GhCombinedStatus {
    #[serde(default)]
    state: String,
    #[serde(default)]
    total_count: u64,
}

#[derive(Debug, Deserialize)]
struct GhReview {
    #[serde(default)]
    user: Option<GhUser>,
    state: String,
}

#[derive(Debug, Deserialize)]
struct GhSearch {
    #[serde(default)]
    items: Vec<GhSearchItem>,
}

#[derive(Debug, Deserialize)]
struct GhSearchItem {
    number: u64,
}

/// Check runs and commit statuses folded into one state: any failure fails, anything unfinished
/// is pending, otherwise passing; nothing reported is `None`.
fn checks_state(runs: &GhCheckRuns, status: &GhCombinedStatus) -> ChecksState {
    let failed = |c: &str| {
        matches!(
            c,
            "failure" | "timed_out" | "cancelled" | "action_required" | "startup_failure"
        )
    };
    let statuses = status.total_count > 0;
    if runs
        .check_runs
        .iter()
        .any(|r| r.conclusion.as_deref().is_some_and(failed))
        || (statuses && matches!(status.state.as_str(), "failure" | "error"))
    {
        return ChecksState::Failing;
    }
    if runs.check_runs.iter().any(|r| r.status != "completed") || (statuses && status.state == "pending") {
        return ChecksState::Pending;
    }
    if runs.check_runs.is_empty() && !statuses {
        ChecksState::None
    } else {
        ChecksState::Passing
    }
}

/// Each reviewer's latest decisive review counts; a dismissal clears it.
fn review_state(reviews: &[GhReview], requested: bool) -> ReviewState {
    let mut decisive: BTreeMap<String, &str> = BTreeMap::new();
    let mut commented = false;
    for review in reviews {
        let who = review.user.as_ref().map_or_else(String::new, |u| u.login.clone());
        match review.state.as_str() {
            "APPROVED" | "CHANGES_REQUESTED" => {
                decisive.insert(who, review.state.as_str());
            }
            "DISMISSED" => {
                decisive.remove(&who);
            }
            "COMMENTED" => commented = true,
            _ => {}
        }
    }
    if decisive.values().any(|s| *s == "CHANGES_REQUESTED") {
        ReviewState::ChangesRequested
    } else if decisive.values().any(|s| *s == "APPROVED") {
        ReviewState::Approved
    } else if requested {
        ReviewState::ReviewRequired
    } else if commented {
        ReviewState::Commented
    } else {
        ReviewState::None
    }
}

fn clip_body(body: &str) -> String {
    match body.char_indices().nth(MAX_BODY_CHARS) {
        Some((i, _)) => format!(
            "{}\n\n_(truncated by Ronin: the full text is in the run's artifacts)_",
            &body[..i]
        ),
        None => body.to_string(),
    }
}

#[async_trait]
impl ScmProvider for GitHubScm {
    fn kind(&self) -> ScmKind {
        ScmKind::GitHub
    }

    async fn prepare_worktree(&self, repo: &RepoRef, task_key: &str, branch: &str) -> Result<Worktree> {
        Self::check_repo(repo)?;
        self.git
            .prepare_worktree(&self.with_clone_url(repo), task_key, branch)
            .await
    }

    async fn diff(&self, worktree: &Worktree) -> Result<DiffStat> {
        self.git.diff(worktree).await
    }

    async fn commit(&self, worktree: &Worktree, spec: &CommitSpec) -> Result<CommitId> {
        self.git.commit(worktree, spec).await
    }

    async fn push(&self, worktree: &Worktree) -> Result<()> {
        self.git.push(worktree).await
    }

    async fn open_pull_request(&self, request: &PrRequest) -> Result<PullRequest> {
        let repo = &request.repo;
        Self::check_repo(repo)?;
        if let Some(existing) = self.open_for_head(repo, &request.head).await? {
            tracing::info!(%repo, number = existing.number, "pull request already open for this branch");
            return Ok(self.enrich(repo, existing).await);
        }

        let body = json!({
            "title": request.title,
            "head": request.head,
            "base": request.base,
            "body": clip_body(&request.body),
            "draft": true,
        });
        let created: GhPull = match self.api.post(&Self::path(repo, "pulls"), &body).await {
            Ok(created) => created,
            Err(e) if is_status(&e, 422) && e.to_string().contains("already exists") => {
                // Opened concurrently since the lookup above.
                match self.open_for_head(repo, &request.head).await? {
                    Some(existing) => existing,
                    None => return Err(e),
                }
            }
            Err(e) if is_status(&e, 422) && e.to_string().to_lowercase().contains("draft") => {
                return Err(RoninError::Unsupported(format!(
                    "{repo} does not allow draft pull requests, and Ronin never opens a ready one; branch `{}` \
                     is pushed for a human to open the PR ({e})",
                    request.head
                )));
            }
            Err(e) => return Err(e),
        };
        if !created.draft {
            tracing::warn!(%repo, number = created.number, "GitHub returned a non-draft pull request");
        }

        let labels: BTreeSet<&str> = request
            .labels
            .iter()
            .map(|l| l.trim())
            .filter(|l| !l.is_empty())
            .collect();
        if !labels.is_empty() {
            let path = Self::path(repo, &format!("issues/{}/labels", created.number));
            if let Err(e) = self.api.post::<_, Value>(&path, &json!({ "labels": labels })).await {
                tracing::warn!(%repo, number = created.number, error = %e, "could not label the pull request");
            }
        }
        Ok(self.enrich(repo, created).await)
    }

    async fn get_pull_request(&self, repo: &RepoRef, number: u64) -> Result<PullRequest> {
        Self::check_repo(repo)?;
        let pull = self.pull(repo, number).await?;
        Ok(self.enrich(repo, pull).await)
    }

    /// Recently updated PRs whose title, branch or body mention `query`, plus GitHub search for
    /// older ones; newest first, at most `max_found`.
    async fn find_pull_requests(&self, repo: &RepoRef, query: &str) -> Result<Vec<PullRequest>> {
        Self::check_repo(repo)?;
        let needle = query.trim().to_lowercase();
        if needle.is_empty() {
            return Ok(Vec::new());
        }
        let recent_query = [
            ("state", "all".to_string()),
            ("sort", "updated".into()),
            ("direction", "desc".into()),
            ("per_page", "100".into()),
        ];
        let recent: Vec<GhPull> = self.api.get(&Self::path(repo, "pulls"), &recent_query).await?;
        let mut found: BTreeMap<u64, Option<GhPull>> = recent
            .into_iter()
            .filter(|p| {
                [p.title.as_str(), p.head.name.as_str(), p.body.as_deref().unwrap_or("")]
                    .iter()
                    .any(|field| field.to_lowercase().contains(&needle))
            })
            .map(|p| (p.number, Some(p)))
            .collect();

        let terms = query.replace('"', " ");
        let search_query = [
            ("q", format!("repo:{} is:pr \"{}\"", repo.slug(), terms.trim())),
            ("sort", "updated".into()),
            ("order", "desc".into()),
            ("per_page", "20".into()),
        ];
        match self.api.get::<GhSearch>("search/issues", &search_query).await {
            Ok(search) => {
                for item in search.items {
                    found.entry(item.number).or_insert(None);
                }
            }
            // Search has its own, tighter rate limit; the recent list still answers.
            Err(e) => tracing::warn!(%repo, error = %e, "pull request search unavailable"),
        }

        let mut out = Vec::new();
        for (number, pull) in found.into_iter().rev().take(self.max_found) {
            let pull = match pull {
                Some(pull) => pull,
                None => self.pull(repo, number).await?,
            };
            out.push(self.enrich(repo, pull).await);
        }
        Ok(out)
    }

    async fn mark_ready(&self, pr: &PullRequest, approval: &Approval) -> Result<PullRequest> {
        Self::check_repo(&pr.repo)?;
        if !approval.is_human() {
            return Err(RoninError::PolicyDenied(format!(
                "marking {}#{} ready for review needs a human approval, not {}",
                pr.repo, pr.number, approval.principal
            )));
        }
        let pull = self.pull(&pr.repo, pr.number).await?;
        if pull.pr_state() != PrState::Draft {
            return Ok(self.enrich(&pr.repo, pull).await);
        }
        let mutation = json!({
            "query": "mutation($id: ID!) { markPullRequestReadyForReview(input: {pullRequestId: $id}) { pullRequest { isDraft } } }",
            "variables": { "id": pull.node_id },
        });
        let reply: Value = self.api.post_url(&self.graphql, &mutation).await?;
        if let Some(errors) = reply.get("errors").and_then(Value::as_array).filter(|e| !e.is_empty()) {
            let messages: Vec<&str> = errors
                .iter()
                .filter_map(|e| e.get("message").and_then(Value::as_str))
                .collect();
            return Err(RoninError::provider(
                "github",
                format!("mark ready: {}", messages.join("; ")),
            ));
        }
        tracing::info!(repo = %pr.repo, number = pr.number, by = %approval.principal, "marked ready for review");
        self.get_pull_request(&pr.repo, pr.number).await
    }

    async fn remove_worktree(&self, worktree: &Worktree) -> Result<()> {
        self.git.remove_worktree(worktree).await
    }

    /// Rebuilt from the files API (one patch per file, up to GitHub's 3000-file cap) so it goes
    /// through the same JSON client, retries and redaction as every other call.
    async fn pull_request_diff(&self, repo: &RepoRef, number: u64) -> Result<String> {
        Self::check_repo(repo)?;
        let mut out = String::new();
        for page in 1..=MAX_FILE_PAGES {
            let query = [("per_page", "100".to_string()), ("page", page.to_string())];
            let files: Vec<GhFile> = self
                .api
                .get(&Self::path(repo, &format!("pulls/{number}/files")), &query)
                .await
                .map_err(|e| {
                    if is_status(&e, 404) {
                        RoninError::not_found("pull request", format!("{repo}#{number}"))
                    } else {
                        e
                    }
                })?;
            let last = files.len() < 100;
            for file in files {
                out.push_str(&file.unified());
            }
            if last {
                break;
            }
        }
        Ok(crate::local::clip_diff(out))
    }

    async fn file_churn(&self, worktree: &Worktree, days: u32, limit: usize) -> Result<Vec<FileChurn>> {
        self.git.file_churn(worktree, days, limit).await
    }

    async fn compare(&self, repo: &RepoRef, base: &str, head: &str) -> Result<String> {
        Self::check_repo(repo)?;
        self.git.compare(&self.with_clone_url(repo), base, head).await
    }
}

/// 30 pages of 100: GitHub's own cap on listed PR files.
const MAX_FILE_PAGES: u32 = 30;

#[derive(Debug, Deserialize)]
struct GhFile {
    filename: String,
    status: String,
    #[serde(default)]
    previous_filename: Option<String>,
    #[serde(default)]
    patch: Option<String>,
}

impl GhFile {
    fn unified(&self) -> String {
        let old = self.previous_filename.as_deref().unwrap_or(&self.filename);
        let (from, to) = match self.status.as_str() {
            "added" => ("/dev/null".to_string(), format!("b/{}", self.filename)),
            "removed" => (format!("a/{old}"), "/dev/null".to_string()),
            _ => (format!("a/{old}"), format!("b/{}", self.filename)),
        };
        let mut out = format!("diff --git a/{old} b/{}\n--- {from}\n+++ {to}\n", self.filename);
        match &self.patch {
            Some(patch) => {
                out.push_str(patch);
                if !patch.ends_with('\n') {
                    out.push('\n');
                }
            }
            // Binary, or too large for GitHub to inline.
            None => out.push_str(&format!("({} without an inline patch)\n", self.status)),
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run(status: &str, conclusion: Option<&str>) -> GhCheckRun {
        GhCheckRun {
            status: status.into(),
            conclusion: conclusion.map(str::to_string),
        }
    }

    fn status(state: &str, total_count: u64) -> GhCombinedStatus {
        GhCombinedStatus {
            state: state.into(),
            total_count,
        }
    }

    #[test]
    fn folds_checks() {
        let none = GhCheckRuns::default();
        assert_eq!(
            checks_state(&none, &status("pending", 0)),
            ChecksState::None,
            "nothing reported"
        );
        let ok = GhCheckRuns {
            check_runs: vec![run("completed", Some("success")), run("completed", Some("skipped"))],
        };
        assert_eq!(checks_state(&ok, &status("pending", 0)), ChecksState::Passing);
        assert_eq!(checks_state(&ok, &status("failure", 1)), ChecksState::Failing);
        let running = GhCheckRuns {
            check_runs: vec![run("in_progress", None), run("completed", Some("success"))],
        };
        assert_eq!(checks_state(&running, &status("success", 1)), ChecksState::Pending);
        let failed = GhCheckRuns {
            check_runs: vec![run("in_progress", None), run("completed", Some("timed_out"))],
        };
        assert_eq!(checks_state(&failed, &status("success", 1)), ChecksState::Failing);
    }

    fn review(who: &str, state: &str) -> GhReview {
        GhReview {
            user: Some(GhUser { login: who.into() }),
            state: state.into(),
        }
    }

    #[test]
    fn latest_decisive_review_wins() {
        assert_eq!(review_state(&[], false), ReviewState::None);
        assert_eq!(review_state(&[], true), ReviewState::ReviewRequired);
        assert_eq!(review_state(&[review("a", "COMMENTED")], false), ReviewState::Commented);
        let changed_mind = [
            review("a", "CHANGES_REQUESTED"),
            review("a", "COMMENTED"),
            review("a", "APPROVED"),
        ];
        assert_eq!(review_state(&changed_mind, false), ReviewState::Approved);
        let split = [review("a", "APPROVED"), review("b", "CHANGES_REQUESTED")];
        assert_eq!(review_state(&split, false), ReviewState::ChangesRequested);
        let dismissed = [review("b", "CHANGES_REQUESTED"), review("b", "DISMISSED")];
        assert_eq!(review_state(&dismissed, true), ReviewState::ReviewRequired);
    }

    #[test]
    fn endpoints_for_cloud_and_enterprise() {
        let (web, graphql) = endpoints("https://api.github.com").unwrap();
        assert_eq!(
            (web.as_str(), graphql.as_str()),
            ("https://github.com", "https://api.github.com/graphql")
        );
        let (web, graphql) = endpoints("https://ghe.acme.test/api/v3/").unwrap();
        assert_eq!(
            (web.as_str(), graphql.as_str()),
            ("https://ghe.acme.test", "https://ghe.acme.test/api/graphql")
        );
        let (web, graphql) = endpoints("http://127.0.0.1:8080").unwrap();
        assert_eq!(
            (web.as_str(), graphql.as_str()),
            ("http://127.0.0.1:8080", "http://127.0.0.1:8080/graphql")
        );
    }

    #[test]
    fn long_bodies_are_clipped() {
        let body = "x".repeat(MAX_BODY_CHARS + 10);
        let clipped = clip_body(&body);
        assert!(clipped.starts_with(&"x".repeat(MAX_BODY_CHARS)) && clipped.ends_with("artifacts)_"));
        assert_eq!(clip_body("short"), "short");
    }
}
