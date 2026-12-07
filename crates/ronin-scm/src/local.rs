//! `LocalGit`: per-task worktrees, diffs, commits and pushes with the user's own git.
//!
//! Layout under the configured workspace:
//!
//! ```text
//! <workspace>/repos/<provider>/<owner>/<name>                 clone (unless the repo names a local_path)
//! <workspace>/worktrees/<provider>/<owner>/<name>/<task-key>  one worktree per task
//! ```
//!
//! Safety rules, enforced here and not left to callers:
//!
//! * Ronin creates and pushes only branches under `branch_prefix` (`ronin/`), never the base or
//!   default branch, and never with force. A rejected push is an error for a human.
//! * Commits happen only on the worktree's own branch, and only from what is in the worktree.
//! * Diffs are computed in a throwaway index, so looking never stages anything.
//! * A worktree with uncommitted changes is not removed.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use ronin_core::policy::Approval;
use ronin_core::repo::{RepoRef, ScmKind};
use ronin_core::secret::Secret;
use ronin_core::traits::scm::{
    CommitId, CommitSpec, DiffStat, FileChange, FileChangeKind, FileChurn, GitIdentity, PrRequest, PullRequest,
    ScmProvider, Worktree,
};
use ronin_core::workspace::RelPath;
use ronin_core::{Result, RoninError};
use serde::{Deserialize, Serialize};

use crate::git::GitRunner;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct LocalGitConfig {
    /// Clones and task worktrees live here.
    pub workspace: PathBuf,
    /// The git executable.
    pub program: String,
    pub remote: String,
    /// Ronin only creates and pushes branches under this prefix.
    pub branch_prefix: String,
    /// The committer, and the author unless a commit names one.
    pub identity: GitIdentity,
    pub timeout_secs: u64,
    /// Fetch before preparing a worktree, so new work starts from the remote's current base.
    pub fetch: bool,
}

impl Default for LocalGitConfig {
    fn default() -> Self {
        Self {
            workspace: PathBuf::from(".ronin/workspace"),
            program: "git".into(),
            remote: "origin".into(),
            branch_prefix: "ronin/".into(),
            identity: GitIdentity {
                name: "Ronin".into(),
                email: "ronin@localhost".into(),
            },
            timeout_secs: 300,
            fetch: true,
        }
    }
}

pub struct LocalGit {
    config: LocalGitConfig,
    git: GitRunner,
}

/// Unique temp index names within this process.
static INDEX_SEQ: AtomicU64 = AtomicU64::new(0);

impl LocalGit {
    pub fn new(mut config: LocalGitConfig) -> Result<Self> {
        config.workspace = std::path::absolute(&config.workspace)
            .map_err(|e| RoninError::Config(format!("workspace `{}`: {e}", config.workspace.display())))?;
        if config.branch_prefix.trim().is_empty() {
            return Err(RoninError::Config("branch_prefix must not be empty".into()));
        }
        let git = GitRunner::new(config.program.clone(), Duration::from_secs(config.timeout_secs.max(5)));
        Ok(Self { config, git })
    }

    /// Authenticates HTTPS git traffic to `url_prefix` (e.g. `https://github.com/`) with a token.
    #[must_use]
    pub fn with_http_auth(mut self, url_prefix: &str, user: &str, token: &Secret) -> Self {
        self.git.add_http_auth(url_prefix, user, token);
        self
    }

    pub fn config(&self) -> &LocalGitConfig {
        &self.config
    }

    pub fn redact(&self, text: &str) -> String {
        self.git.redact(text)
    }

    /// Where the repository's checkout is: its `local_path`, or Ronin's clone.
    pub fn source_dir(&self, repo: &RepoRef) -> PathBuf {
        match &repo.local_path {
            Some(path) => path.clone(),
            None => self
                .config
                .workspace
                .join("repos")
                .join(segment(&repo.provider.to_string()))
                .join(segment(&repo.owner))
                .join(segment(&repo.name)),
        }
    }

    pub fn worktree_dir(&self, repo: &RepoRef, task_key: &str) -> PathBuf {
        self.config
            .workspace
            .join("worktrees")
            .join(segment(&repo.provider.to_string()))
            .join(segment(&repo.owner))
            .join(segment(&repo.name))
            .join(segment(task_key))
    }

    fn check_branch(&self, branch: &str, repo: &RepoRef, base: Option<&str>) -> Result<()> {
        let denied = |why: String| Err(RoninError::PolicyDenied(format!("branch `{branch}`: {why}")));
        if !branch.starts_with(&self.config.branch_prefix) || branch.len() <= self.config.branch_prefix.len() {
            return denied(format!(
                "Ronin only works on branches under `{}`",
                self.config.branch_prefix
            ));
        }
        if branch == repo.default_branch || Some(branch) == base {
            return denied("is the base branch".into());
        }
        let bad = branch.starts_with('-')
            || branch.contains("..")
            || branch.contains("@{")
            || branch.ends_with('/')
            || branch.ends_with(".lock")
            || branch
                .chars()
                .any(|c| c.is_whitespace() || c.is_control() || "~^:?*[\\".contains(c));
        if bad {
            return Err(RoninError::invalid_input(format!(
                "`{branch}` is not a valid branch name"
            )));
        }
        Ok(())
    }

    async fn is_repo(&self, dir: &Path) -> bool {
        dir.is_dir()
            && self
                .git
                .run(dir, &["rev-parse", "--is-inside-work-tree"], None, &[])
                .await
                .is_ok_and(|o| o.success() && o.stdout.trim() == "true")
    }

    async fn has_ref(&self, dir: &Path, name: &str) -> Result<bool> {
        Ok(self
            .git
            .run(dir, &["show-ref", "--verify", "--quiet", name], None, &[])
            .await?
            .success())
    }

    async fn has_remote(&self, dir: &Path) -> Result<bool> {
        let remotes = self.git.ok(dir, &["remote"]).await?;
        Ok(remotes.lines().any(|r| r.trim() == self.config.remote))
    }

    /// The checkout worktrees are made from, cloning it first if Ronin manages it.
    async fn ensure_source(&self, repo: &RepoRef) -> Result<PathBuf> {
        let dir = self.source_dir(repo);
        if self.is_repo(&dir).await {
            return Ok(dir);
        }
        if repo.local_path.is_some() {
            return Err(RoninError::Config(format!(
                "{repo}: `{}` is not a git checkout",
                dir.display()
            )));
        }
        let url = repo.clone_url.as_deref().ok_or_else(|| {
            RoninError::Config(format!("{repo}: no clone_url or local_path to create a worktree from"))
        })?;
        if url.starts_with('-') {
            return Err(RoninError::invalid_input(format!("{repo}: invalid clone url")));
        }
        if dir.exists() && std::fs::read_dir(&dir).is_ok_and(|mut d| d.next().is_some()) {
            return Err(RoninError::Config(format!(
                "{repo}: `{}` exists but is not a git checkout; remove it or set local_path",
                dir.display()
            )));
        }
        let parent = dir.parent().unwrap_or(&self.config.workspace);
        tokio::fs::create_dir_all(parent).await?;
        let target = dir.to_string_lossy().into_owned();
        tracing::info!(%repo, path = %target, "cloning");
        self.git
            .ok(parent, &["clone", "--origin", &self.config.remote, "--", url, &target])
            .await?;
        Ok(dir)
    }

    /// No changes and no untracked files: switching branches loses nothing.
    async fn is_clean(&self, dir: &Path) -> Result<bool> {
        Ok(self
            .git
            .ok(dir, &["status", "--porcelain", "--untracked-files=all"])
            .await?
            .trim()
            .is_empty())
    }

    async fn current_branch(&self, dir: &Path) -> Result<String> {
        Ok(self
            .git
            .ok(dir, &["rev-parse", "--abbrev-ref", "HEAD"])
            .await?
            .trim()
            .to_string())
    }

    async fn head(&self, dir: &Path) -> Result<CommitId> {
        Ok(CommitId(
            self.git.ok(dir, &["rev-parse", "HEAD"]).await?.trim().to_string(),
        ))
    }

    /// Refuses to act on a worktree that is not on its own branch.
    async fn on_branch(&self, worktree: &Worktree) -> Result<()> {
        let current = self.current_branch(&worktree.path).await?;
        if current != worktree.branch {
            return Err(RoninError::PolicyDenied(format!(
                "worktree `{}` is on `{current}`, not `{}`",
                worktree.path.display(),
                worktree.branch
            )));
        }
        Ok(())
    }

    /// Runs `f` against a throwaway index seeded from `HEAD`, then deletes it.
    async fn with_temp_index<T>(&self, dir: &Path, f: impl AsyncFnOnce(&[(&str, &str)]) -> Result<T>) -> Result<T> {
        let seq = INDEX_SEQ.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!("ronin-index-{}-{seq}", std::process::id()));
        let index = path.to_string_lossy().into_owned();
        let env = [("GIT_INDEX_FILE", index.as_str())];
        let result = async {
            self.git.ok_with(dir, &["read-tree", "HEAD"], None, &env).await?;
            f(&env).await
        }
        .await;
        let _ = tokio::fs::remove_file(&path).await;
        let _ = tokio::fs::remove_file(format!("{index}.lock")).await;
        result
    }
}

/// One safe path segment from an owner, repo name or task key.
fn segment(raw: &str) -> String {
    let cleaned: String = raw
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || "._-".contains(c) {
                c
            } else {
                '-'
            }
        })
        .collect();
    let cleaned = cleaned.trim_matches(['.', '-']).to_string();
    if cleaned.is_empty() { "_".into() } else { cleaned }
}

/// `git diff --name-status -z`: `M\0path\0`, `R100\0old\0new\0`.
fn parse_name_status(out: &str) -> BTreeMap<String, FileChangeKind> {
    let mut kinds = BTreeMap::new();
    let mut tokens = out.split('\0').filter(|t| !t.is_empty());
    while let Some(status) = tokens.next() {
        let kind = match status.chars().next() {
            Some('A' | 'C') => FileChangeKind::Added,
            Some('D') => FileChangeKind::Deleted,
            Some('R') => FileChangeKind::Renamed,
            _ => FileChangeKind::Modified,
        };
        if matches!(status.chars().next(), Some('R' | 'C')) {
            tokens.next();
        }
        if let Some(path) = tokens.next() {
            kinds.insert(path.to_string(), kind);
        }
    }
    kinds
}

/// `git diff --numstat -z`: `ins\tdel\tpath\0`, or `ins\tdel\t\0old\0new\0` for a rename;
/// binary files report `-`.
fn parse_numstat(out: &str) -> BTreeMap<String, (u32, u32)> {
    let mut counts = BTreeMap::new();
    let mut tokens = out.split('\0');
    while let Some(token) = tokens.next() {
        let mut parts = token.splitn(3, '\t');
        let (Some(ins), Some(del), Some(path)) = (parts.next(), parts.next(), parts.next()) else {
            continue;
        };
        let path = if path.is_empty() {
            tokens.next();
            tokens.next().unwrap_or_default()
        } else {
            path
        };
        counts.insert(path.to_string(), (ins.parse().unwrap_or(0), del.parse().unwrap_or(0)));
    }
    counts
}

#[async_trait]
impl ScmProvider for LocalGit {
    fn kind(&self) -> ScmKind {
        ScmKind::LocalGit
    }

    async fn prepare_worktree(&self, repo: &RepoRef, task_key: &str, branch: &str) -> Result<Worktree> {
        self.check_branch(branch, repo, None)?;
        let source = self.ensure_source(repo).await?;
        let worktree = Worktree {
            repo: repo.clone(),
            path: self.worktree_dir(repo, task_key),
            branch: branch.to_string(),
            base: repo.default_branch.clone(),
            task_key: task_key.to_string(),
        };

        // Resuming: the worktree is already there on the right branch. Another mode on the same
        // task left it on its own branch: a clean one switches over (that branch and its commits
        // stay), one holding uncommitted work is never touched.
        let mut reuse = false;
        if worktree.path.exists() {
            if !self.is_repo(&worktree.path).await {
                return Err(RoninError::Config(format!(
                    "`{}` exists but is not a git worktree; remove it by hand",
                    worktree.path.display()
                )));
            }
            let current = self.current_branch(&worktree.path).await?;
            if current == branch {
                return Ok(worktree);
            }
            if !self.is_clean(&worktree.path).await? {
                return Err(RoninError::Config(format!(
                    "`{}` holds uncommitted work on `{current}`; finish or discard it there before a run on \
                     `{branch}`",
                    worktree.path.display()
                )));
            }
            reuse = true;
        }

        let remote = self.has_remote(&source).await?;
        if remote && self.config.fetch {
            self.git.ok(&source, &["fetch", "--prune", &self.config.remote]).await?;
        }
        let remote_base = format!("refs/remotes/{}/{}", self.config.remote, repo.default_branch);
        let local_base = format!("refs/heads/{}", repo.default_branch);
        let base = if remote && self.has_ref(&source, &remote_base).await? {
            remote_base
        } else if self.has_ref(&source, &local_base).await? {
            local_base
        } else {
            return Err(RoninError::not_found(
                "base branch",
                format!("{repo}@{}", repo.default_branch),
            ));
        };

        if reuse {
            let dir = &worktree.path;
            if self.has_ref(&source, &format!("refs/heads/{branch}")).await? {
                self.git.ok(dir, &["switch", branch]).await?;
            } else {
                self.git.ok(dir, &["switch", "--no-track", "-c", branch, &base]).await?;
            }
            tracing::info!(%repo, %branch, path = %dir.display(), "worktree switched to a new branch");
            return Ok(worktree);
        }

        self.git.ok(&source, &["worktree", "prune"]).await?;
        if let Some(parent) = worktree.path.parent() {
            tokio::fs::create_dir_all(parent).await?;
        }
        let path = worktree.path.to_string_lossy().into_owned();
        if self.has_ref(&source, &format!("refs/heads/{branch}")).await? {
            // The branch survives a removed worktree: pick the work back up.
            self.git.ok(&source, &["worktree", "add", &path, branch]).await?;
        } else {
            self.git
                .ok(&source, &["worktree", "add", "--no-track", "-b", branch, &path, &base])
                .await?;
        }
        tracing::info!(%repo, %branch, path = %path, "worktree ready");
        Ok(worktree)
    }

    async fn diff(&self, worktree: &Worktree) -> Result<DiffStat> {
        let dir = &worktree.path;
        let (names, numbers) = self
            .with_temp_index(dir, async |env| {
                self.git.ok_with(dir, &["add", "--all"], None, env).await?;
                let names = self
                    .git
                    .ok_with(dir, &["diff", "--cached", "-M", "--name-status", "-z"], None, env)
                    .await?;
                let numbers = self
                    .git
                    .ok_with(dir, &["diff", "--cached", "-M", "--numstat", "-z"], None, env)
                    .await?;
                Ok((names, numbers))
            })
            .await?;
        let counts = parse_numstat(&numbers);
        let files = parse_name_status(&names)
            .into_iter()
            .map(|(path, kind)| {
                let (insertions, deletions) = counts.get(&path).copied().unwrap_or_default();
                FileChange {
                    path,
                    kind,
                    insertions,
                    deletions,
                }
            })
            .collect();
        Ok(DiffStat { files })
    }

    async fn commit(&self, worktree: &Worktree, spec: &CommitSpec) -> Result<CommitId> {
        spec.message.validate()?;
        self.on_branch(worktree).await?;
        let dir = &worktree.path;

        let mut paths = Vec::with_capacity(spec.paths.len());
        for path in &spec.paths {
            let text = path
                .to_str()
                .ok_or_else(|| RoninError::invalid_input("commit path is not UTF-8"))?;
            paths.push(RelPath::new(text)?.to_string());
        }
        let mut add = vec!["add", "--all"];
        if !paths.is_empty() {
            add.push("--");
            add.extend(paths.iter().map(String::as_str));
        }
        self.git.ok(dir, &add).await?;

        // Nothing staged: the commit already happened (a resumed run) or there is nothing to do.
        let staged = self.git.run(dir, &["diff", "--cached", "--quiet"], None, &[]).await?;
        match staged.code {
            Some(0) => return self.head(dir).await,
            Some(1) => {}
            _ => return Err(self.git.failure(&["diff", "--cached"], &staged)),
        }

        let author = spec.author.as_ref().unwrap_or(&self.config.identity);
        let committer = &self.config.identity;
        let env = [
            ("GIT_AUTHOR_NAME", author.name.as_str()),
            ("GIT_AUTHOR_EMAIL", author.email.as_str()),
            ("GIT_COMMITTER_NAME", committer.name.as_str()),
            ("GIT_COMMITTER_EMAIL", committer.email.as_str()),
        ];
        // `whitespace` cleanup keeps Markdown headings (`## Why`) that the default would strip.
        let message = spec.message.to_string();
        self.git
            .ok_with(
                dir,
                &["commit", "--cleanup=whitespace", "-F", "-"],
                Some(&message),
                &env,
            )
            .await?;
        let id = self.head(dir).await?;
        tracing::info!(branch = %worktree.branch, commit = %id, "committed");
        Ok(id)
    }

    async fn push(&self, worktree: &Worktree) -> Result<()> {
        self.check_branch(&worktree.branch, &worktree.repo, Some(&worktree.base))?;
        self.on_branch(worktree).await?;
        let dir = &worktree.path;
        if !self.has_remote(dir).await? {
            return Err(RoninError::Unsupported(format!(
                "{}: no remote `{}` to push to",
                worktree.repo, self.config.remote
            )));
        }
        let refspec = format!("refs/heads/{0}:refs/heads/{0}", worktree.branch);
        let args = ["push", "--porcelain", &self.config.remote, &refspec];
        let output = self.git.run(dir, &args, None, &[]).await?;
        if output.success() {
            return Ok(());
        }
        let text = format!("{}\n{}", output.stdout, output.stderr);
        if text.contains("[rejected]") || text.contains("non-fast-forward") || text.contains("fetch first") {
            return Err(RoninError::provider(
                "git",
                format!(
                    "push of `{}` was rejected: the remote branch has commits this run did not make. Ronin never \
                     force-pushes; a human must reconcile the branch",
                    worktree.branch
                ),
            ));
        }
        Err(self.git.failure(&args, &output))
    }

    async fn open_pull_request(&self, request: &PrRequest) -> Result<PullRequest> {
        Err(RoninError::Unsupported(format!(
            "{}: plain git has no pull requests; branch `{}` is pushed for a human to open one",
            request.repo, request.head
        )))
    }

    async fn get_pull_request(&self, repo: &RepoRef, number: u64) -> Result<PullRequest> {
        Err(RoninError::not_found("pull request", format!("{repo}#{number}")))
    }

    /// Plain git has none.
    async fn find_pull_requests(&self, _repo: &RepoRef, _query: &str) -> Result<Vec<PullRequest>> {
        Ok(Vec::new())
    }

    async fn mark_ready(&self, pr: &PullRequest, _approval: &Approval) -> Result<PullRequest> {
        Err(RoninError::Unsupported(format!(
            "{}: plain git has no pull requests",
            pr.repo
        )))
    }

    async fn remove_worktree(&self, worktree: &Worktree) -> Result<()> {
        let source = self.source_dir(&worktree.repo);
        if worktree.path.exists() {
            let status = self.git.ok(&worktree.path, &["status", "--porcelain"]).await?;
            if !status.trim().is_empty() {
                return Err(RoninError::PolicyDenied(format!(
                    "worktree `{}` has uncommitted changes; not removing it",
                    worktree.path.display()
                )));
            }
            let path = worktree.path.to_string_lossy().into_owned();
            self.git.ok(&source, &["worktree", "remove", &path]).await?;
        }
        if self.is_repo(&source).await {
            self.git.ok(&source, &["worktree", "prune"]).await?;
        }
        Ok(())
    }

    async fn file_churn(&self, worktree: &Worktree, days: u32, limit: usize) -> Result<Vec<FileChurn>> {
        let since = format!("--since={}.days", days.max(1));
        let log = self
            .git
            .ok(
                &worktree.path,
                &["log", "--no-merges", "--name-only", "--pretty=format:", &since, "HEAD"],
            )
            .await?;
        Ok(count_churn(&log, limit))
    }

    async fn compare(&self, repo: &RepoRef, base: &str, head: &str) -> Result<String> {
        let source = self.ensure_source(repo).await?;
        if self.config.fetch && self.has_remote(&source).await? {
            self.git.ok(&source, &["fetch", "--prune", &self.config.remote]).await?;
        }
        let base = self.resolve(&source, repo, base).await?;
        let head = self.resolve(&source, repo, head).await?;
        let range = format!("{base}...{head}");
        let diff = self
            .git
            .ok(&source, &["diff", "--no-color", "--no-ext-diff", "-M", &range])
            .await?;
        Ok(clip_diff(diff))
    }
}

/// `git log --name-only` output → per-file counts, most changed first (ties by path).
pub(crate) fn count_churn(log: &str, limit: usize) -> Vec<FileChurn> {
    let mut counts: BTreeMap<&str, u32> = BTreeMap::new();
    for line in log.lines().map(str::trim).filter(|l| !l.is_empty()) {
        *counts.entry(line).or_default() += 1;
    }
    let mut churn: Vec<FileChurn> = counts
        .into_iter()
        .map(|(path, commits)| FileChurn {
            path: path.to_string(),
            commits,
        })
        .collect();
    churn.sort_by(|a, b| b.commits.cmp(&a.commits).then_with(|| a.path.cmp(&b.path)));
    churn.truncate(limit);
    churn
}

/// Diffs past this are cut: a review of a larger change is not a review anyone can act on.
pub const MAX_DIFF_BYTES: usize = 400_000;

pub(crate) fn clip_diff(mut diff: String) -> String {
    if diff.len() > MAX_DIFF_BYTES {
        let mut end = MAX_DIFF_BYTES;
        while !diff.is_char_boundary(end) {
            end -= 1;
        }
        diff.truncate(end);
        diff.push_str("\n… diff truncated\n");
    }
    diff
}

impl LocalGit {
    /// A branch name (local first, then the remote's) or a commit id, as a full ref git cannot
    /// mistake for an option.
    async fn resolve(&self, source: &Path, repo: &RepoRef, name: &str) -> Result<String> {
        let name = name.trim();
        let plausible = !name.is_empty()
            && !name.starts_with('-')
            && !name.contains("..")
            && name.chars().all(|c| c.is_ascii_alphanumeric() || "/-_.".contains(c));
        if !plausible {
            return Err(RoninError::invalid_input(format!("`{name}` is not a branch or commit")));
        }
        for candidate in [
            format!("refs/heads/{name}"),
            format!("refs/remotes/{}/{name}", self.config.remote),
        ] {
            if self.has_ref(source, &candidate).await? {
                return Ok(candidate);
            }
        }
        if (7..=40).contains(&name.len()) && name.chars().all(|c| c.is_ascii_hexdigit()) {
            let spec = format!("{name}^{{commit}}");
            if let Ok(id) = self.git.ok(source, &["rev-parse", "--verify", "--quiet", &spec]).await {
                return Ok(id.trim().to_string());
            }
        }
        Err(RoninError::not_found("branch", format!("{repo}@{name}")))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn segments_are_safe() {
        assert_eq!(segment("PROJ-42"), "PROJ-42");
        assert_eq!(segment("org/project"), "org-project");
        assert_eq!(segment(".."), "_");
        assert_eq!(segment("a b:c"), "a-b-c");
    }

    #[test]
    fn parses_diff_output() {
        let names = "M\0src/lib.rs\0A\0src/new.rs\0R087\0old.rs\0moved.rs\0D\0gone.rs\0";
        let kinds = parse_name_status(names);
        assert_eq!(kinds["src/lib.rs"], FileChangeKind::Modified);
        assert_eq!(kinds["src/new.rs"], FileChangeKind::Added);
        assert_eq!(kinds["moved.rs"], FileChangeKind::Renamed);
        assert_eq!(kinds["gone.rs"], FileChangeKind::Deleted);
        assert!(!kinds.contains_key("old.rs"));

        let numbers = "3\t1\tsrc/lib.rs\0-\t-\tlogo.png\x001\t1\t\0old.rs\0moved.rs\0";
        let counts = parse_numstat(numbers);
        assert_eq!(counts["src/lib.rs"], (3, 1));
        assert_eq!(counts["logo.png"], (0, 0));
        assert_eq!(counts["moved.rs"], (1, 1));
    }

    #[test]
    fn branch_rules() {
        let git = LocalGit::new(LocalGitConfig::default()).unwrap();
        let repo = RepoRef::new(ScmKind::GitHub, "acme", "api");
        assert!(git.check_branch("ronin/feat/proj-42-x", &repo, None).is_ok());
        assert!(matches!(
            git.check_branch("feature/x", &repo, None),
            Err(RoninError::PolicyDenied(_))
        ));
        assert!(matches!(
            git.check_branch("ronin/", &repo, None),
            Err(RoninError::PolicyDenied(_))
        ));
        let main = repo.clone().with_default_branch("ronin/main");
        assert!(matches!(
            git.check_branch("ronin/main", &main, None),
            Err(RoninError::PolicyDenied(_))
        ));
        assert!(git.check_branch("ronin/feat/a..b", &repo, None).is_err());
        assert!(git.check_branch("ronin/feat/a b", &repo, None).is_err());
    }
}
