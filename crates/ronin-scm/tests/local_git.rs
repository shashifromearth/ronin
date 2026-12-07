//! LocalGit against real repositories: a bare "remote", a seed clone that plays the humans, and
//! Ronin's own clone and worktrees under a scratch workspace.

use std::path::{Path, PathBuf};
use std::process::Command;

use ronin_core::RoninError;
use ronin_core::repo::{RepoRef, ScmKind};
use ronin_core::secret::Secret;
use ronin_core::traits::scm::{
    CommitSpec, CommitType, ConventionalCommit, FileChangeKind, GitIdentity, ScmProvider, Worktree,
};
use ronin_scm::{LocalGit, LocalGitConfig};

const BRANCH: &str = "ronin/feat/proj-42-add-login-rate-limit";

/// Runs git as a human would, failing the test on error.
fn git(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .current_dir(dir)
        .args([
            "-c",
            "user.name=Human",
            "-c",
            "user.email=human@example.com",
            "-c",
            "commit.gpgsign=false",
        ])
        .args(args)
        .output()
        .expect("git runs");
    assert!(
        out.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

struct Fixture {
    root: PathBuf,
    remote: PathBuf,
    seed: PathBuf,
}

impl Fixture {
    fn new(name: &str) -> Self {
        let root = std::env::temp_dir()
            .join("ronin-scm-tests")
            .join(format!("{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let remote = root.join("remote.git");
        let seed = root.join("seed");
        git(
            &root,
            &["init", "--bare", "--initial-branch=main", remote.to_str().unwrap()],
        );
        git(&root, &["clone", remote.to_str().unwrap(), seed.to_str().unwrap()]);
        git(&seed, &["checkout", "-B", "main"]);
        write(&seed, "src/lib.rs", "pub fn limit() -> u32 {\n    10\n}\n");
        write(
            &seed,
            "src/old.rs",
            "pub fn old() {}\npub fn kept() {}\npub fn also_kept() {}\n",
        );
        write(&seed, "README.md", "# api\n");
        write(&seed, ".gitignore", "target/\n");
        git(&seed, &["add", "--all"]);
        git(&seed, &["commit", "-m", "chore: initial"]);
        git(&seed, &["push", "origin", "main"]);
        Self { root, remote, seed }
    }

    fn repo(&self) -> RepoRef {
        let mut repo = RepoRef::new(ScmKind::GitHub, "acme", "api");
        repo.clone_url = Some(self.remote.to_string_lossy().into_owned());
        repo
    }

    fn scm(&self) -> LocalGit {
        LocalGit::new(LocalGitConfig {
            workspace: self.root.join("ws"),
            ..Default::default()
        })
        .unwrap()
    }

    fn remote_ref(&self, branch: &str) -> String {
        git(&self.remote, &["rev-parse", &format!("refs/heads/{branch}")])
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

fn write(dir: &Path, path: &str, text: &str) {
    let path = dir.join(path);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, text).unwrap();
}

fn message() -> ConventionalCommit {
    ConventionalCommit::new(CommitType::Feat, "limit failed logins to 5 per minute")
        .with_scope("auth")
        .with_body("## Why\nBrute force protection.")
        .with_trailer("Refs", "PROJ-42")
}

fn spec() -> CommitSpec {
    CommitSpec {
        message: message(),
        paths: Vec::new(),
        author: None,
    }
}

async fn prepared(fx: &Fixture, scm: &LocalGit) -> Worktree {
    scm.prepare_worktree(&fx.repo(), "PROJ-42", BRANCH).await.unwrap()
}

#[tokio::test]
async fn prepares_from_a_fresh_clone_and_resumes() {
    let fx = Fixture::new("prepare");
    let scm = fx.scm();
    let wt = prepared(&fx, &scm).await;

    assert!(
        wt.path.ends_with(Path::new("worktrees/github/acme/api/PROJ-42")),
        "{}",
        wt.path.display()
    );
    assert_eq!((wt.branch.as_str(), wt.base.as_str()), (BRANCH, "main"));
    assert!(wt.path.join("src/lib.rs").exists());
    assert_eq!(git(&wt.path, &["rev-parse", "--abbrev-ref", "HEAD"]), BRANCH);
    assert_eq!(
        git(&wt.path, &["rev-parse", "HEAD"]),
        fx.remote_ref("main"),
        "starts at the remote base"
    );
    let tracking = Command::new("git")
        .current_dir(&wt.path)
        .args(["config", "--get", &format!("branch.{BRANCH}.merge")])
        .output()
        .unwrap();
    assert!(
        !tracking.status.success(),
        "the task branch tracks nothing, so a bare `git push` cannot hit main"
    );

    // Same call again: the same worktree, untouched.
    write(&wt.path, "scratch.txt", "work in progress\n");
    let again = prepared(&fx, &scm).await;
    assert_eq!(again, wt);
    assert!(wt.path.join("scratch.txt").exists());
}

#[tokio::test]
async fn diffs_without_staging_then_commits_and_pushes() {
    let fx = Fixture::new("commit");
    let scm = fx.scm();
    let wt = prepared(&fx, &scm).await;

    write(
        &wt.path,
        "src/lib.rs",
        "pub fn limit() -> u32 {\n    5\n}\n\npub fn window() -> u32 {\n    60\n}\n",
    );
    write(&wt.path, "src/new.rs", "pub fn new() {}\n");
    std::fs::rename(wt.path.join("src/old.rs"), wt.path.join("src/moved.rs")).unwrap();
    std::fs::remove_file(wt.path.join("README.md")).unwrap();
    write(&wt.path, "target/debug/junk", "ignored\n");

    let diff = scm.diff(&wt).await.unwrap();
    let got: Vec<(&str, FileChangeKind, u32, u32)> = diff
        .files
        .iter()
        .map(|f| (f.path.as_str(), f.kind, f.insertions, f.deletions))
        .collect();
    assert_eq!(
        got,
        vec![
            ("README.md", FileChangeKind::Deleted, 0, 1),
            ("src/lib.rs", FileChangeKind::Modified, 5, 1),
            ("src/moved.rs", FileChangeKind::Renamed, 0, 0),
            ("src/new.rs", FileChangeKind::Added, 1, 0),
        ]
    );
    assert!(
        git(&wt.path, &["diff", "--cached", "--name-only"]).is_empty(),
        "looking staged nothing"
    );

    let id = scm.commit(&wt, &spec()).await.unwrap();
    assert_eq!(git(&wt.path, &["rev-parse", "HEAD"]), id.0);
    let logged = git(&wt.path, &["log", "-1", "--format=%an <%ae>%n%cn%n%B"]);
    assert!(
        logged.starts_with("Ronin <ronin@localhost>\nRonin\nfeat(auth): limit failed logins"),
        "{logged}"
    );
    assert!(
        logged.contains("## Why\nBrute force protection."),
        "Markdown headings survive:\n{logged}"
    );
    assert!(logged.ends_with("Refs: PROJ-42"), "{logged}");
    assert!(git(&wt.path, &["status", "--porcelain"]).is_empty());
    assert!(scm.diff(&wt).await.unwrap().is_empty());

    // A replayed commit step is a no-op.
    assert_eq!(scm.commit(&wt, &spec()).await.unwrap(), id);

    scm.push(&wt).await.unwrap();
    assert_eq!(fx.remote_ref(BRANCH), id.0);
    scm.push(&wt).await.unwrap();
    assert_eq!(
        fx.remote_ref("main"),
        git(&fx.seed, &["rev-parse", "HEAD"]),
        "main untouched"
    );
}

#[tokio::test]
async fn commits_name_the_author_and_only_the_given_paths() {
    let fx = Fixture::new("paths");
    let scm = fx.scm();
    let wt = prepared(&fx, &scm).await;
    write(&wt.path, "src/lib.rs", "pub fn limit() -> u32 {\n    5\n}\n");
    write(&wt.path, "notes.txt", "not part of the change\n");

    let spec = CommitSpec {
        message: message(),
        paths: vec!["src/lib.rs".into()],
        author: Some(GitIdentity {
            name: "Alice".into(),
            email: "alice@example.com".into(),
        }),
    };
    scm.commit(&wt, &spec).await.unwrap();
    assert_eq!(git(&wt.path, &["log", "-1", "--format=%an|%cn"]), "Alice|Ronin");
    assert_eq!(git(&wt.path, &["status", "--porcelain"]), "?? notes.txt");

    let escape = CommitSpec {
        paths: vec!["../seed/src/lib.rs".into()],
        ..spec
    };
    assert!(matches!(
        scm.commit(&wt, &escape).await,
        Err(RoninError::PolicyDenied(_))
    ));
}

#[tokio::test]
async fn never_force_pushes_over_someone_elses_commits() {
    let fx = Fixture::new("force");
    let scm = fx.scm();
    let wt = prepared(&fx, &scm).await;
    write(&wt.path, "src/lib.rs", "pub fn limit() -> u32 {\n    5\n}\n");
    scm.commit(&wt, &spec()).await.unwrap();
    scm.push(&wt).await.unwrap();

    // A human adds a commit to the task branch on the remote.
    git(&fx.seed, &["fetch", "origin"]);
    git(&fx.seed, &["checkout", "-b", "theirs", &format!("origin/{BRANCH}")]);
    write(&fx.seed, "src/human.rs", "pub fn human() {}\n");
    git(&fx.seed, &["add", "--all"]);
    git(&fx.seed, &["commit", "-m", "fix: human touch"]);
    git(&fx.seed, &["push", "origin", &format!("HEAD:refs/heads/{BRANCH}")]);
    let theirs = fx.remote_ref(BRANCH);

    write(&wt.path, "src/lib.rs", "pub fn limit() -> u32 {\n    4\n}\n");
    scm.commit(
        &wt,
        &CommitSpec {
            message: ConventionalCommit::new(CommitType::Fix, "lower again"),
            ..spec()
        },
    )
    .await
    .unwrap();
    let err = scm.push(&wt).await.unwrap_err().to_string();
    assert!(err.contains("never force-pushes"), "{err}");
    assert_eq!(fx.remote_ref(BRANCH), theirs, "their commit survives");
}

#[tokio::test]
async fn refuses_branches_outside_the_prefix_and_the_base() {
    let fx = Fixture::new("branches");
    let scm = fx.scm();
    let err = scm
        .prepare_worktree(&fx.repo(), "PROJ-42", "feature/x")
        .await
        .unwrap_err();
    assert!(matches!(err, RoninError::PolicyDenied(_)), "{err}");

    let mut wt = prepared(&fx, &scm).await;
    wt.branch = "main".into();
    assert!(matches!(scm.push(&wt).await, Err(RoninError::PolicyDenied(_))));
    assert!(
        matches!(scm.commit(&wt, &spec()).await, Err(RoninError::PolicyDenied(_))),
        "not on its branch"
    );
}

#[tokio::test]
async fn keeps_dirty_worktrees_and_resumes_removed_ones() {
    let fx = Fixture::new("remove");
    let scm = fx.scm();
    let wt = prepared(&fx, &scm).await;
    write(&wt.path, "src/lib.rs", "pub fn limit() -> u32 {\n    5\n}\n");
    assert!(matches!(
        scm.remove_worktree(&wt).await,
        Err(RoninError::PolicyDenied(_))
    ));
    assert!(wt.path.exists());

    let id = scm.commit(&wt, &spec()).await.unwrap();
    scm.remove_worktree(&wt).await.unwrap();
    assert!(!wt.path.exists());
    scm.remove_worktree(&wt).await.unwrap();

    // The branch outlives the worktree: preparing again picks the work back up.
    let again = prepared(&fx, &scm).await;
    assert_eq!(git(&again.path, &["rev-parse", "HEAD"]), id.0);
}

/// One task, two modes: the second run's branch takes over a clean worktree (the first branch
/// and its commits stay), and a worktree holding uncommitted work is never switched.
#[tokio::test]
async fn another_mode_on_the_same_task_switches_a_clean_worktree() {
    const DOCS: &str = "ronin/docs/proj-42-add-login-rate-limit";
    let fx = Fixture::new("switch");
    let scm = fx.scm();
    let wt = prepared(&fx, &scm).await;
    write(&wt.path, "src/lib.rs", "pub fn limit() -> u32 {\n    5\n}\n");
    let feat = scm.commit(&wt, &spec()).await.unwrap();

    let docs = scm.prepare_worktree(&fx.repo(), "PROJ-42", DOCS).await.unwrap();
    assert_eq!(docs.path, wt.path, "same folder");
    assert_eq!(git(&docs.path, &["rev-parse", "--abbrev-ref", "HEAD"]), DOCS);
    assert_eq!(
        git(&docs.path, &["rev-parse", "HEAD"]),
        git(&fx.seed, &["rev-parse", "HEAD"]),
        "the new branch starts from main, not from the other mode's work"
    );
    assert_eq!(
        git(&docs.path, &["rev-parse", BRANCH]),
        feat.0,
        "the first branch keeps its commit"
    );

    // Back to the first branch (it exists): picks its work up again.
    let back = prepared(&fx, &scm).await;
    assert_eq!(git(&back.path, &["rev-parse", "HEAD"]), feat.0);

    // Uncommitted work, even an untracked file, stays where it is.
    write(&back.path, "notes.txt", "half done\n");
    let refused = scm.prepare_worktree(&fx.repo(), "PROJ-42", DOCS).await;
    assert!(
        matches!(&refused, Err(RoninError::Config(m)) if m.contains("uncommitted work")),
        "{refused:?}"
    );
    assert_eq!(git(&back.path, &["rev-parse", "--abbrev-ref", "HEAD"]), BRANCH);
}

/// A user whose global git converts line endings (core.autocrlf=true, common on Windows) must not
/// get converted files in Ronin's worktrees: ASCII files git takes for text (generated PDFs,
/// fixtures) would change bytes and fail tests that pass in CI.
#[tokio::test]
async fn worktrees_hold_the_committed_bytes_whatever_autocrlf_says() {
    let fx = Fixture::new("autocrlf");
    write(
        &fx.seed,
        "samples/form.pdf",
        "%PDF-1.3\n1 0 obj\n<< /Type /Catalog >>\nendobj\n%%EOF\n",
    );
    git(&fx.seed, &["add", "--all"]);
    git(&fx.seed, &["commit", "-m", "test: sample pdf"]);
    git(&fx.seed, &["push", "origin", "main"]);

    // The checkout's own config says "convert" (as a user's global config would); Ronin's git
    // runs must override it. Set it, then let Ronin check the worktree out again.
    let scm = fx.scm();
    let first = prepared(&fx, &scm).await;
    git(&first.path, &["config", "core.autocrlf", "true"]);
    scm.remove_worktree(&first).await.unwrap();
    let wt = prepared(&fx, &scm).await;
    let bytes = std::fs::read(wt.path.join("samples/form.pdf")).unwrap();
    assert!(!bytes.contains(&b'\r'), "no CRLF written into a committed LF file");
    assert!(scm.diff(&wt).await.unwrap().files.is_empty(), "and no phantom change");
}

#[tokio::test]
async fn local_checkouts_work_without_a_remote() {
    let fx = Fixture::new("solo");
    let solo = fx.root.join("solo");
    std::fs::create_dir_all(&solo).unwrap();
    git(&solo, &["init", "--initial-branch=main"]);
    write(&solo, "a.txt", "a\n");
    git(&solo, &["add", "--all"]);
    git(&solo, &["commit", "-m", "chore: init"]);

    let repo: RepoRef = format!("local_git:{}", solo.display()).parse().unwrap();
    let scm = fx.scm();
    let wt = scm
        .prepare_worktree(&repo, "LOCAL-1", "ronin/feat/local-1")
        .await
        .unwrap();
    assert!(wt.path.join("a.txt").exists());
    write(&wt.path, "a.txt", "b\n");
    scm.commit(&wt, &spec()).await.unwrap();
    assert!(matches!(scm.push(&wt).await, Err(RoninError::Unsupported(_))));
    assert!(scm.find_pull_requests(&repo, "LOCAL-1").await.unwrap().is_empty());
}

#[tokio::test]
async fn credentials_never_appear_in_errors() {
    let fx = Fixture::new("secrets");
    let token = Secret::new("ghs_supersecrettokenvalue1234567890");
    let scm = LocalGit::new(LocalGitConfig {
        workspace: fx.root.join("ws"),
        timeout_secs: 30,
        ..Default::default()
    })
    .unwrap()
    .with_http_auth("https://127.0.0.1:9/", "x-access-token", &token);
    let mut repo = RepoRef::new(ScmKind::GitHub, "acme", "api");
    repo.clone_url = Some(format!(
        "https://x-access-token:{}@127.0.0.1:9/acme/api.git",
        token.expose()
    ));
    let err = scm
        .prepare_worktree(&repo, "PROJ-42", BRANCH)
        .await
        .unwrap_err()
        .to_string();
    assert!(err.starts_with("git: git clone"), "{err}");
    assert!(!err.contains(token.expose()), "{err}");
}

#[tokio::test]
async fn compares_a_pushed_branch_against_main_for_review() {
    let fx = Fixture::new("compare");
    // A human pushes a feature branch; Ronin has never seen it.
    git(&fx.seed, &["checkout", "-b", "feature/tweak"]);
    write(&fx.seed, "src/lib.rs", "pub fn limit() -> u32 {\n    5\n}\n");
    git(&fx.seed, &["commit", "-am", "fix: lower the limit"]);
    git(&fx.seed, &["push", "origin", "feature/tweak"]);
    // main moves on afterwards: the three-dot diff must not show that change.
    git(&fx.seed, &["checkout", "main"]);
    write(&fx.seed, "README.md", "# api\n\nmoved on\n");
    git(&fx.seed, &["commit", "-am", "docs: readme"]);
    git(&fx.seed, &["push", "origin", "main"]);

    let scm = fx.scm();
    let diff = scm.compare(&fx.repo(), "main", "feature/tweak").await.unwrap();
    assert!(diff.contains("diff --git a/src/lib.rs b/src/lib.rs"), "{diff}");
    assert!(diff.contains("-    10") && diff.contains("+    5"), "{diff}");
    assert!(!diff.contains("README.md"), "only what the branch adds: {diff}");

    let missing = scm.compare(&fx.repo(), "main", "no/such-branch").await;
    assert!(matches!(missing, Err(RoninError::NotFound { .. })), "{missing:?}");
    let hostile = scm.compare(&fx.repo(), "main", "--output=/tmp/x").await;
    assert!(matches!(hostile, Err(RoninError::InvalidInput(_))), "{hostile:?}");
}

#[tokio::test]
async fn churn_counts_commits_per_file_in_the_worktree_history() {
    let fx = Fixture::new("churn");
    for n in 0..3 {
        write(
            &fx.seed,
            "src/lib.rs",
            &format!("pub fn limit() -> u32 {{\n    {n}\n}}\n"),
        );
        git(&fx.seed, &["commit", "-am", &format!("fix: tweak {n}")]);
    }
    write(&fx.seed, "README.md", "# api\n\nmore\n");
    git(&fx.seed, &["commit", "-am", "docs: readme"]);
    git(&fx.seed, &["push", "origin", "main"]);

    let scm = fx.scm();
    let worktree = prepared(&fx, &scm).await;
    let churn = scm.file_churn(&worktree, 30, 2).await.unwrap();
    assert_eq!(churn.len(), 2);
    assert_eq!(
        (churn[0].path.as_str(), churn[0].commits),
        ("src/lib.rs", 4),
        "{churn:?}"
    );
    assert_eq!(churn[1].path, "README.md", "{churn:?}");
}
