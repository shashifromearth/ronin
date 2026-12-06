use std::fmt;
use std::path::PathBuf;
use std::str::FromStr;
use std::sync::LazyLock;

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use regex::Regex;
use serde::{Deserialize, Serialize};

use crate::budget::Usd;
use crate::ids::RunId;
use crate::mode::ModeKind;
use crate::policy::Approval;
use crate::repo::{RepoRef, ScmKind};
use crate::{Result, RoninError};

str_enum! {
    pub enum PrState {
        Draft => "draft",
        Open => "open",
        Merged => "merged",
        Closed => "closed",
    }
}

str_enum! {
    pub enum ChecksState {
        None => "none",
        Pending => "pending",
        Passing => "passing",
        Failing => "failing",
    }
}

str_enum! {
    pub enum ReviewState {
        None => "none",
        ReviewRequired => "review_required",
        Commented => "commented",
        ChangesRequested => "changes_requested",
        Approved => "approved",
    }
}

/// Live PR state, as the host reports it now. StatusReporter trusts this over memory for "now".
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PullRequest {
    pub repo: RepoRef,
    pub number: u64,
    pub url: String,
    pub title: String,
    #[serde(default)]
    pub body: String,
    pub head: String,
    pub base: String,
    pub state: PrState,
    pub checks: ChecksState,
    pub review: ReviewState,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub author: Option<String>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub merged_at: Option<DateTime<Utc>>,
}

impl PullRequest {
    pub fn is_draft(&self) -> bool {
        self.state == PrState::Draft
    }
}

/// A per-task git worktree: `<workspace>/<repo>/<task-key>` on branch `ronin/<kind>/<slug>`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Worktree {
    pub repo: RepoRef,
    pub path: PathBuf,
    pub branch: String,
    pub base: String,
    pub task_key: String,
}

str_enum! {
    pub enum CommitType {
        Feat => "feat",
        Fix => "fix",
        Docs => "docs",
        Test => "test",
        Refactor => "refactor",
        Perf => "perf",
        Build => "build",
        Ci => "ci",
        Chore => "chore",
        Style => "style",
        Revert => "revert",
    }
}

/// `type(scope)!: subject` plus body and trailers.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConventionalCommit {
    pub kind: CommitType,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scope: Option<String>,
    #[serde(default)]
    pub breaking: bool,
    pub subject: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub body: Option<String>,
    /// Git trailers, e.g. `("Refs", "PROJ-42")`.
    #[serde(default)]
    pub trailers: Vec<(String, String)>,
}

static HEADER: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^(?P<kind>[A-Za-z]+)(?:\((?P<scope>[^()\s]+)\))?(?P<bang>!)?: (?P<subject>\S.*)$")
        .expect("valid header regex")
});

impl ConventionalCommit {
    pub const MAX_HEADER_LEN: usize = 72;

    pub fn new(kind: CommitType, subject: impl Into<String>) -> Self {
        Self {
            kind,
            scope: None,
            breaking: false,
            subject: subject.into(),
            body: None,
            trailers: Vec::new(),
        }
    }

    #[must_use]
    pub fn with_scope(mut self, scope: impl Into<String>) -> Self {
        self.scope = Some(scope.into());
        self
    }

    #[must_use]
    pub fn with_body(mut self, body: impl Into<String>) -> Self {
        self.body = Some(body.into());
        self
    }

    #[must_use]
    pub fn breaking(mut self) -> Self {
        self.breaking = true;
        self
    }

    /// Adds a trailer unless one with the same key and value is already there.
    #[must_use]
    pub fn with_trailer(mut self, key: impl Into<String>, value: impl Into<String>) -> Self {
        let pair = (key.into(), value.into());
        if !self.trailers.contains(&pair) {
            self.trailers.push(pair);
        }
        self
    }

    pub fn header(&self) -> String {
        let scope = self.scope.as_ref().map(|s| format!("({s})")).unwrap_or_default();
        let bang = if self.breaking { "!" } else { "" };
        format!("{}{scope}{bang}: {}", self.kind, self.subject)
    }

    pub fn validate(&self) -> Result<()> {
        let bad = |why: String| Err(RoninError::invalid_input(format!("commit message: {why}")));
        let subject = self.subject.trim();
        if subject.is_empty() {
            return bad("empty subject".into());
        }
        if subject.contains('\n') {
            return bad("subject must be one line".into());
        }
        if subject.ends_with('.') {
            return bad("subject must not end with a period".into());
        }
        if let Some(scope) = &self.scope
            && (scope.is_empty() || !scope.chars().all(|c| c.is_ascii_alphanumeric() || "-_/.".contains(c)))
        {
            return bad(format!("invalid scope `{scope}`"));
        }
        let len = self.header().chars().count();
        if len > Self::MAX_HEADER_LEN {
            return bad(format!("header is {len} chars (max {})", Self::MAX_HEADER_LEN));
        }
        Ok(())
    }
}

impl fmt::Display for ConventionalCommit {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.header())?;
        if let Some(body) = self.body.as_deref().map(str::trim).filter(|b| !b.is_empty()) {
            write!(f, "\n\n{body}")?;
        }
        if !self.trailers.is_empty() {
            f.write_str("\n")?;
            for (key, value) in &self.trailers {
                write!(f, "\n{key}: {value}")?;
            }
        }
        Ok(())
    }
}

/// Parses a header line (`feat(api)!: add limits`); body and trailers are left empty.
impl FromStr for ConventionalCommit {
    type Err = RoninError;

    fn from_str(s: &str) -> Result<Self> {
        let line = s.lines().next().unwrap_or("").trim();
        let caps = HEADER
            .captures(line)
            .ok_or_else(|| RoninError::invalid_input(format!("not a conventional commit header: `{line}`")))?;
        Ok(Self {
            kind: caps["kind"].parse()?,
            scope: caps.name("scope").map(|m| m.as_str().to_string()),
            breaking: caps.name("bang").is_some(),
            subject: caps["subject"].trim().to_string(),
            body: None,
            trailers: Vec::new(),
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GitIdentity {
    pub name: String,
    pub email: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CommitSpec {
    pub message: ConventionalCommit,
    /// Paths to stage. Empty stages every change in the worktree.
    #[serde(default)]
    pub paths: Vec<PathBuf>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub author: Option<GitIdentity>,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(transparent)]
pub struct CommitId(pub String);

impl fmt::Display for CommitId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

str_enum! {
    pub enum FileChangeKind {
        Added => "added",
        Modified => "modified",
        Deleted => "deleted",
        Renamed => "renamed",
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileChange {
    /// Repo-relative, forward slashes.
    pub path: String,
    pub kind: FileChangeKind,
    pub insertions: u32,
    pub deletions: u32,
}

/// Uncommitted changes in a worktree (staged and unstaged, including untracked files).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiffStat {
    pub files: Vec<FileChange>,
}

impl DiffStat {
    pub fn is_empty(&self) -> bool {
        self.files.is_empty()
    }

    pub fn paths(&self) -> impl Iterator<Item = &str> {
        self.files.iter().map(|f| f.path.as_str())
    }

    pub fn insertions(&self) -> u64 {
        self.files.iter().map(|f| u64::from(f.insertions)).sum()
    }

    pub fn deletions(&self) -> u64 {
        self.files.iter().map(|f| u64::from(f.deletions)).sum()
    }
}

/// Every PR Ronin opens is a draft. There is deliberately no field to ask for anything else:
/// promotion is [`ScmProvider::mark_ready`], which needs a human [`Approval`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PrRequest {
    pub repo: RepoRef,
    pub head: String,
    pub base: String,
    pub title: String,
    pub body: String,
    #[serde(default)]
    pub labels: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Verification {
    pub check: String,
    /// `None`: not run.
    pub passed: Option<bool>,
    #[serde(default)]
    pub summary: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunFooter {
    pub run_id: RunId,
    pub mode: ModeKind,
    pub tokens: u64,
    pub cost: Usd,
}

/// The draft PR body template from the operating contract.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PrBody {
    pub what: String,
    pub why: String,
    pub how: Vec<String>,
    pub verification: Vec<Verification>,
    pub risks: String,
    /// Set when Ronin implemented the safest version of an approach it disagrees with.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub disagreement: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub run: Option<RunFooter>,
}

impl fmt::Display for PrBody {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        writeln!(f, "## What\n{}\n", self.what.trim())?;
        writeln!(f, "## Why\n{}\n", self.why.trim())?;
        writeln!(f, "## How")?;
        for item in &self.how {
            writeln!(f, "- {}", item.trim())?;
        }
        writeln!(f, "\n## Verification")?;
        for v in &self.verification {
            let (mark, result) = match v.passed {
                Some(true) => ("x", "pass"),
                Some(false) => (" ", "FAIL"),
                None => (" ", "not run"),
            };
            let summary = if v.summary.trim().is_empty() {
                String::new()
            } else {
                format!(": {}", v.summary.trim())
            };
            writeln!(f, "- [{mark}] `{}` — {result}{summary}", v.check)?;
        }
        write!(f, "\n## Risks & rollback\n{}", self.risks.trim())?;
        if let Some(d) = &self.disagreement {
            write!(f, "\n\n## Disagreement\n{}", d.trim())?;
        }
        if let Some(run) = &self.run {
            write!(
                f,
                "\n\n## Ronin run\n{} · mode={} · tokens={} · cost=~{}",
                run.run_id, run.mode, run.tokens, run.cost
            )?;
        }
        Ok(())
    }
}

/// `ronin/<feat|fix|test|docs>/<task-key>-<title-slug>`.
pub fn task_branch_name(mode: ModeKind, task_key: &str, title: &str) -> String {
    let kind = match mode {
        ModeKind::BugFix => "fix",
        ModeKind::Tester => "test",
        ModeKind::Docs => "docs",
        _ => "feat",
    };
    format!("ronin/{kind}/{}", slugify(&format!("{task_key} {title}"), 48))
}

fn slugify(text: &str, max: usize) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        if c.is_ascii_alphanumeric() {
            out.push(c.to_ascii_lowercase());
        } else if !out.ends_with('-') && !out.is_empty() {
            out.push('-');
        }
    }
    out.truncate(max);
    out.trim_end_matches('-').to_string()
}

/// One file's change count over a window of history.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileChurn {
    pub path: String,
    pub commits: u32,
}

/// LocalGit, GitHub, GitLab, Azure Repos. Hosted providers compose a local git implementation
/// for the worktree half and add the PR half.
///
/// Every method is safe to repeat: preparing an existing worktree returns it, opening a PR for a
/// branch that already has one returns that PR, committing with nothing staged returns `HEAD`.
/// Pushes never force.
#[async_trait]
pub trait ScmProvider: Send + Sync {
    fn kind(&self) -> ScmKind;

    async fn prepare_worktree(&self, repo: &RepoRef, task_key: &str, branch: &str) -> Result<Worktree>;

    async fn diff(&self, worktree: &Worktree) -> Result<DiffStat>;

    async fn commit(&self, worktree: &Worktree, spec: &CommitSpec) -> Result<CommitId>;

    async fn push(&self, worktree: &Worktree) -> Result<()>;

    /// Always opens a draft.
    async fn open_pull_request(&self, request: &PrRequest) -> Result<PullRequest>;

    async fn get_pull_request(&self, repo: &RepoRef, number: u64) -> Result<PullRequest>;

    /// PRs whose title, branch or body mention `query` (usually a task key), newest first.
    async fn find_pull_requests(&self, repo: &RepoRef, query: &str) -> Result<Vec<PullRequest>>;

    /// Draft → ready for review. Requires a human approval; never called from inside a run.
    async fn mark_ready(&self, pr: &PullRequest, approval: &Approval) -> Result<PullRequest>;

    async fn remove_worktree(&self, worktree: &Worktree) -> Result<()>;

    /// The PR's changes as a unified diff, for Review. Hosts without pull requests say
    /// `Unsupported`; review a branch with [`ScmProvider::compare`] instead.
    async fn pull_request_diff(&self, repo: &RepoRef, number: u64) -> Result<String> {
        let _ = (repo, number);
        Err(crate::RoninError::Unsupported(format!(
            "{} has no pull requests to diff",
            self.kind()
        )))
    }

    /// How often each file changed in the worktree's history over the last `days`, most changed
    /// first, at most `limit` files: the hotspots Analysis reports. Merges are skipped.
    async fn file_churn(&self, worktree: &Worktree, days: u32, limit: usize) -> Result<Vec<FileChurn>> {
        let _ = (worktree, days, limit);
        Err(crate::RoninError::Unsupported(format!(
            "{} has no history to read",
            self.kind()
        )))
    }

    /// `base...head` (what `head` adds since it forked from `base`) as a unified diff, from the
    /// local clone. Branch names resolve locally first, then on the remote.
    async fn compare(&self, repo: &RepoRef, base: &str, head: &str) -> Result<String> {
        let _ = (repo, base, head);
        Err(crate::RoninError::Unsupported(format!(
            "{} cannot compare branches",
            self.kind()
        )))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn commit_header_and_trailers() {
        let c = ConventionalCommit::new(CommitType::Feat, "add per-IP login rate limit")
            .with_scope("auth")
            .with_body("Five attempts per minute.")
            .with_trailer("Refs", "PROJ-42")
            .with_trailer("Refs", "PROJ-42");
        c.validate().unwrap();
        assert_eq!(
            c.to_string(),
            "feat(auth): add per-IP login rate limit\n\nFive attempts per minute.\n\nRefs: PROJ-42"
        );
    }

    #[test]
    fn commit_validation() {
        assert!(ConventionalCommit::new(CommitType::Fix, "").validate().is_err());
        assert!(
            ConventionalCommit::new(CommitType::Fix, "trailing period.")
                .validate()
                .is_err()
        );
        assert!(
            ConventionalCommit::new(CommitType::Fix, "x".repeat(80))
                .validate()
                .is_err()
        );
    }

    #[test]
    fn parses_headers() {
        let c: ConventionalCommit = "feat(api)!: drop v1 endpoints".parse().unwrap();
        assert_eq!(
            (c.kind, c.scope.as_deref(), c.breaking),
            (CommitType::Feat, Some("api"), true)
        );
        assert!("added stuff".parse::<ConventionalCommit>().is_err());
    }

    #[test]
    fn branch_names() {
        assert_eq!(
            task_branch_name(ModeKind::BugFix, "PROJ-42", "Login: 500 on empty password!"),
            "ronin/fix/proj-42-login-500-on-empty-password"
        );
        let long = task_branch_name(ModeKind::Development, "PROJ-1", &"word ".repeat(30));
        assert!(long.len() <= "ronin/feat/".len() + 48 && !long.ends_with('-'));
    }

    #[test]
    fn pr_body_template() {
        let body = PrBody {
            what: "Adds a login rate limit.".into(),
            why: "PROJ-42: brute force protection.".into(),
            how: vec!["src/limits.rs: token bucket".into()],
            verification: vec![
                Verification {
                    check: "cargo test".into(),
                    passed: Some(true),
                    summary: "42 passed".into(),
                },
                Verification {
                    check: "cargo clippy".into(),
                    passed: None,
                    summary: String::new(),
                },
            ],
            risks: "Revert the commit.".into(),
            disagreement: None,
            run: None,
        }
        .to_string();
        assert!(body.contains("- [x] `cargo test` — pass: 42 passed"));
        assert!(body.contains("- [ ] `cargo clippy` — not run"));
        assert!(body.ends_with("## Risks & rollback\nRevert the commit."));
    }
}
