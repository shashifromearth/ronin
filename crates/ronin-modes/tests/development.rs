//! DevelopmentMode end to end: a real Cargo crate on disk, real `cargo` checks, scripted model
//! replies, and the mock SCM standing in for git and the host.

use std::path::PathBuf;
use std::sync::Arc;

use ronin_core::RoninError;
use ronin_core::artifact::ArtifactKind;
use ronin_core::budget::Budget;
use ronin_core::context::RunContext;
use ronin_core::draft::{ChannelKind, DraftStatus, DraftTarget};
use ronin_core::mock::{MockKit, MockLlm, MockScm, sample_task};
use ronin_core::mode::ModeKind;
use ronin_core::repo::ScmKind;
use ronin_core::report::{EscalationTrigger, TerminatorStatus};
use ronin_core::run::Run;
use ronin_core::task::Task;
use ronin_core::traits::mode::{AgentMode, ModeOutcome};
use ronin_core::traits::scm::{DiffStat, FileChange, FileChangeKind};
use ronin_core::traits::store::{ArtifactFilter, ArtifactStore, DraftFilter, DraftStore, RunStore};
use ronin_core::traits::workspace::CommandSpec;
use ronin_modes::{DevelopmentConfig, DevelopmentMode, ProjectCommands, mode_for};

const LIB: &str = "/// Failed login attempts allowed per minute.
pub fn limit() -> u32 {
    10
}

#[cfg(test)]
mod tests {
    #[test]
    fn limit_is_positive() {
        assert!(super::limit() > 0);
    }
}
";

const OTHER: &str = "pub fn untouched() {}\n";

/// A scratch repository at `<root>/api/PROJ-42`, where the mock SCM puts the task worktree.
struct Repo {
    root: PathBuf,
}

impl Repo {
    fn new(name: &str, lib: Option<&str>) -> Self {
        let root = std::env::temp_dir()
            .join("ronin-dev-tests")
            .join(format!("{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let repo = Self { root };
        let dir = repo.worktree();
        std::fs::create_dir_all(dir.join("src")).unwrap();
        match lib {
            Some(lib) => {
                std::fs::write(
                    dir.join("Cargo.toml"),
                    "[package]\nname = \"api\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[workspace]\n",
                )
                .unwrap();
                std::fs::write(dir.join("src/lib.rs"), lib).unwrap();
                std::fs::write(dir.join("src/other.rs"), OTHER).unwrap();
            }
            None => std::fs::write(dir.join("README.md"), "# api\n").unwrap(),
        }
        repo
    }

    fn worktree(&self) -> PathBuf {
        self.root.join("api").join("PROJ-42")
    }

    fn read(&self, path: &str) -> String {
        std::fs::read_to_string(self.worktree().join(path)).unwrap()
    }

    fn exists(&self, path: &str) -> bool {
        self.worktree().join(path).exists()
    }
}

impl Drop for Repo {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

fn cargo_commands() -> ProjectCommands {
    ProjectCommands {
        check: vec![CommandSpec::parse("cargo check --offline --quiet --all-targets").unwrap()],
        test: vec![CommandSpec::parse("cargo test --offline --quiet").unwrap()],
        ..Default::default()
    }
}

fn mode(fix_attempts: u32) -> DevelopmentMode {
    DevelopmentMode::new().with_config(DevelopmentConfig {
        commands: Some(cargo_commands()),
        max_fix_attempts: fix_attempts,
        ..Default::default()
    })
}

fn kit(repo: &Repo, script: &[&str]) -> MockKit {
    let mut kit = MockKit::new();
    kit.llm = Arc::new(MockLlm::with_script(script.iter().copied()));
    kit.scm = Arc::new(MockScm::new(ScmKind::GitHub).with_root(&repo.root));
    kit.scm.set_diff(DiffStat {
        files: vec![FileChange {
            path: "src/lib.rs".into(),
            kind: FileChangeKind::Modified,
            insertions: 6,
            deletions: 1,
        }],
    });
    kit
}

async fn context(kit: &MockKit, task: Task, reply_to: Option<DraftTarget>) -> RunContext {
    let mut run = Run::new(&task, ModeKind::Development, Budget::default());
    if let Some(target) = reply_to {
        run = run.with_reply_to(target);
    }
    kit.store.insert_run(&run).await.unwrap();
    RunContext::open(run, task, Arc::new(kit.services())).await.unwrap()
}

async fn run(kit: &MockKit, mode: &DevelopmentMode, reply_to: Option<DraftTarget>) -> (ModeOutcome, RunContext) {
    let mut ctx = context(kit, sample_task("PROJ-42", "Add login rate limit"), reply_to).await;
    mode.preflight(&ctx).await.unwrap();
    let outcome = mode.execute(&mut ctx).await.unwrap();
    (outcome, ctx)
}

fn blocked_by(outcome: &ModeOutcome) -> &EscalationTrigger {
    assert_eq!(outcome.status, TerminatorStatus::Blocked, "{}", outcome.card);
    outcome
        .escalation
        .as_ref()
        .and_then(|e| e.trigger.as_ref())
        .expect("a trigger")
}

fn prompt(kit: &MockKit, index: usize) -> String {
    kit.llm.requests()[index]
        .messages
        .iter()
        .map(|m| m.content.clone())
        .collect::<Vec<_>>()
        .join("\n")
}

const RECON: &str = r#"{"files": ["src/lib.rs", "does/not/exist.rs"], "search": ["limit"]}"#;

fn plan(files: &[&str]) -> String {
    serde_json::json!({
        "restatement": "Lower the failed-login limit to 5 per minute and cover it with a test.",
        "acceptance_criteria": ["returns 429 after 5 failed attempts per minute"],
        "unknowns": [],
        "blocking_question": "",
        "steps": [{ "title": "Set the limit to 5 and test it", "files": files, "verification": "cargo test" }],
        "commit": { "type": "feat", "scope": "auth", "subject": "limit failed logins to 5 per minute" },
        "risks": ["Clients retrying aggressively will hit the limit sooner"],
        "memory_refs": [],
        "disagreement": ""
    })
    .to_string()
}

fn edits(edits: &[(&str, &str, &str)]) -> String {
    let edits: Vec<_> = edits
        .iter()
        .map(|(path, find, replace)| serde_json::json!({ "path": path, "find": find, "replace": replace }))
        .collect();
    serde_json::json!({ "edits": edits, "note": "" }).to_string()
}

fn good_edit() -> String {
    edits(&[
        ("src/lib.rs", "    10\n", "    5\n"),
        (
            "src/lib.rs",
            "        assert!(super::limit() > 0);\n    }\n",
            "        assert!(super::limit() > 0);\n    }\n\n    #[test]\n    fn limit_is_five() {\n        assert_eq!(super::limit(), 5);\n    }\n",
        ),
    ])
}

#[tokio::test]
async fn implements_verifies_and_opens_a_draft_pr() {
    let repo = Repo::new("success", Some(LIB));
    let plan = plan(&["src/lib.rs"]);
    let edit = good_edit();
    let kit = kit(&repo, &[RECON, &plan, &edit]);
    let slack = DraftTarget::new(ChannelKind::Slack, "#eng");
    let (outcome, ctx) = run(&kit, &mode(2), Some(slack)).await;

    assert_eq!(outcome.status, TerminatorStatus::Success, "{}", outcome.card);
    let lib = repo.read("src/lib.rs");
    assert!(lib.contains("    5\n") && lib.contains("fn limit_is_five"), "{lib}");
    assert_eq!(repo.read("src/other.rs"), OTHER, "nothing unrelated touched");
    assert_eq!(kit.llm.requests().len(), 3, "recon, plan, one edit");
    assert!(
        prompt(&kit, 1).contains("=== src/lib.rs ==="),
        "the plan sees the file it asked for"
    );

    // Conventional commit with the run trailers, pushed, then a draft PR with the contract body.
    let commits = kit.scm.commits();
    assert_eq!(commits.len(), 1);
    assert!(
        commits[0].starts_with("feat(auth): limit failed logins to 5 per minute"),
        "{}",
        commits[0]
    );
    assert!(
        commits[0].contains("Refs: PROJ-42") && commits[0].contains("Ronin-Run: "),
        "{}",
        commits[0]
    );
    assert_eq!(kit.scm.pushes().len(), 1);
    let prs = kit.scm.pull_requests();
    assert_eq!(prs.len(), 1);
    assert!(prs[0].is_draft());
    let body = &prs[0].body;
    for needle in [
        "Lower the failed-login limit",
        "PROJ-42",
        "`src/lib.rs` (modified, +6/-1)",
        "cargo test --offline --quiet",
        "Rollback",
    ] {
        assert!(body.contains(needle), "PR body lacks {needle:?}:\n{body}");
    }

    // The card: what was done, with proof, and the human's next step.
    let card = &outcome.card;
    assert!(
        card.done[0].starts_with("Opened draft PR #1 `feat(auth): limit failed logins"),
        "{card}"
    );
    assert!(card.done.iter().any(|d| d.starts_with("Baseline green")), "{card}");
    assert!(card.proof.contains(&prs[0].url), "{card}");
    assert!(
        card.proof
            .iter()
            .any(|p| p == "`unit · cargo test --offline --quiet` — pass, 2 passed"),
        "{card}"
    );
    assert!(card.risks.iter().any(|r| r.contains("retrying aggressively")), "{card}");
    assert!(card.next.contains("--mark-ready"));
    assert!(
        outcome.lessons.starts_with("PROJ-42: Lower the failed-login limit"),
        "{}",
        outcome.lessons
    );

    // Plan, verification report and PR link recorded; the reply is a draft, never sent.
    let artifacts = kit.store.list_artifacts(&ArtifactFilter::default()).await.unwrap();
    for (kind, name) in [
        (ArtifactKind::Plan, "plan.md"),
        (ArtifactKind::TestReport, "verification.txt"),
        (ArtifactKind::PullRequest, "PR #1"),
    ] {
        assert!(
            artifacts.iter().any(|a| a.kind == kind && a.name == name),
            "missing {name}"
        );
    }
    let drafts = kit.store.list_drafts(&DraftFilter::default()).await.unwrap();
    assert_eq!(drafts.len(), 1);
    assert_eq!(drafts[0].status, DraftStatus::Pending);
    assert!(kit.slack.sent().is_empty());
    assert!(
        kit.memory
            .records()
            .iter()
            .any(|r| r.text.starts_with("Draft PR #1 for PROJ-42"))
    );

    let done = ctx.terminator(outcome.status).to_string();
    assert!(done.starts_with("RONIN_DONE · run_id="), "{done}");
    assert!(
        done.contains("mode=development") && done.contains("status=success"),
        "{done}"
    );
}

#[tokio::test]
async fn a_dry_run_verifies_the_change_and_stops_before_committing() {
    let repo = Repo::new("dry", Some(LIB));
    // Dry runs get a scratch worktree of their own, next to the real one.
    let scratch = repo.root.join("api").join("PROJ-42-dry-run");
    std::fs::rename(repo.worktree(), &scratch).unwrap();
    let plan = plan(&["src/lib.rs"]);
    let edit = good_edit();
    let kit = kit(&repo, &[RECON, &plan, &edit]);
    let task = sample_task("PROJ-42", "Add login rate limit");
    let run = Run::new(&task, ModeKind::Development, Budget::default()).with_dry_run(true);
    kit.store.insert_run(&run).await.unwrap();
    let mut ctx = RunContext::open(run, task, Arc::new(kit.services())).await.unwrap();
    let outcome = mode(2).execute(&mut ctx).await.unwrap();

    assert_eq!(outcome.status, TerminatorStatus::Success, "{}", outcome.card);
    assert!(
        outcome.card.done[0].starts_with("Dry run: made and verified the change"),
        "{}",
        outcome.card
    );
    assert!(outcome.card.next.contains("without --dry-run"), "{}", outcome.card);
    let edited = std::fs::read_to_string(scratch.join("src/lib.rs")).unwrap();
    assert!(
        edited.contains("fn limit_is_five"),
        "the change is left in the scratch worktree"
    );
    assert!(!repo.worktree().exists(), "the real worktree is not touched");
    assert!(kit.scm.commits().is_empty() && kit.scm.pushes().is_empty() && kit.scm.pull_requests().is_empty());
}

#[tokio::test]
async fn a_failing_check_is_fed_back_and_fixed() {
    let repo = Repo::new("retry", Some(LIB));
    let plan = plan(&["src/lib.rs"]);
    let broken = edits(&[("src/lib.rs", "    10\n", "    five\n")]);
    let fixed = edits(&[("src/lib.rs", "    five\n", "    5\n")]);
    let kit = kit(&repo, &[RECON, &plan, &broken, &fixed]);
    let (outcome, _) = run(&kit, &mode(2), None).await;

    assert_eq!(outcome.status, TerminatorStatus::Success, "{}", outcome.card);
    assert_eq!(kit.llm.requests().len(), 4);
    let retry = prompt(&kit, 3);
    assert!(retry.contains("Your previous attempt failed"), "{retry}");
    assert!(
        retry.contains("`cargo check --offline --quiet --all-targets` failed"),
        "{retry}"
    );
    assert!(
        retry.contains("cannot find value `five`"),
        "the compiler's complaint reaches the model:\n{retry}"
    );
    assert!(retry.contains("    five\n"), "the retry shows the file as it now is");
    assert!(repo.read("src/lib.rs").contains("    5\n"));
}

#[tokio::test]
async fn a_step_that_keeps_failing_stops_without_committing() {
    let repo = Repo::new("exhausted", Some(LIB));
    let plan = plan(&["src/lib.rs"]);
    let broken = edits(&[("src/lib.rs", "    10\n", "    five\n")]);
    let miss = edits(&[("src/lib.rs", "    ten\n", "    5\n")]);
    let kit = kit(&repo, &[RECON, &plan, &broken, &miss]);
    let (outcome, _) = run(&kit, &mode(1), Some(DraftTarget::new(ChannelKind::Slack, "#eng"))).await;

    assert!(matches!(blocked_by(&outcome), EscalationTrigger::Other));
    let escalation = outcome.escalation.as_ref().unwrap().to_string();
    assert!(
        escalation.starts_with("BLOCKED · step 1 (Set the limit to 5 and test it) still fails after 2 attempt(s)"),
        "{escalation}"
    );
    assert!(kit.scm.commits().is_empty() && kit.scm.pull_requests().is_empty());
    assert!(
        outcome.card.done.iter().any(|d| d.starts_with("Planned 1 step(s)")),
        "{}",
        outcome.card
    );
    let artifacts = kit.store.list_artifacts(&ArtifactFilter::default()).await.unwrap();
    assert!(artifacts.iter().any(|a| a.name == "step-1-failure.txt"));
    assert!(
        artifacts
            .iter()
            .any(|a| a.kind == ArtifactKind::RunLog && a.name == "blocked.md")
    );
    let drafts = kit.store.list_drafts(&DraftFilter::default()).await.unwrap();
    assert_eq!(drafts.len(), 1, "the human hears about the block, as a draft");
}

#[tokio::test]
async fn a_failing_baseline_is_reported_not_fixed() {
    let lib = LIB.replace("assert!(super::limit() > 0);", "assert!(super::limit() > 100);");
    let repo = Repo::new("baseline", Some(&lib));
    let kit = kit(&repo, &[]);
    let (outcome, _) = run(&kit, &mode(2), None).await;

    assert!(matches!(blocked_by(&outcome), EscalationTrigger::FailingBaseline));
    assert!(kit.llm.requests().is_empty(), "no tokens spent on a red baseline");
    assert_eq!(repo.read("src/lib.rs"), lib);
    assert!(
        outcome
            .card
            .risks
            .iter()
            .any(|r| r.starts_with("Baseline `cargo test --offline --quiet` fails")),
        "{}",
        outcome.card
    );
    let artifacts = kit.store.list_artifacts(&ArtifactFilter::default()).await.unwrap();
    assert!(
        artifacts
            .iter()
            .any(|a| a.kind == ArtifactKind::TestReport && a.name == "baseline.txt")
    );
}

#[tokio::test]
async fn planned_migrations_escalate_before_any_edit() {
    let repo = Repo::new("migration", Some(LIB));
    let plan = plan(&["src/lib.rs", "migrations/0002_login_limits.sql"]);
    let edit = good_edit();
    let kit = kit(&repo, &[RECON, &plan, &edit]);
    let (outcome, _) = run(&kit, &mode(2), None).await;

    assert!(matches!(
        blocked_by(&outcome),
        EscalationTrigger::SensitiveChange { .. }
    ));
    assert_eq!(kit.llm.requests().len(), 2, "no edit requested");
    assert_eq!(repo.read("src/lib.rs"), LIB);
    assert!(!repo.exists("migrations"));
}

#[tokio::test]
async fn edits_to_unseen_files_are_refused_then_shown() {
    let repo = Repo::new("unseen", Some(LIB));
    let plan = plan(&["src/lib.rs"]);
    let blind = edits(&[("src/other.rs", "pub fn untouched() {}", "pub fn touched() {}")]);
    let edit = good_edit();
    let kit = kit(&repo, &[RECON, &plan, &blind, &edit]);
    let (outcome, _) = run(&kit, &mode(2), None).await;

    assert_eq!(outcome.status, TerminatorStatus::Success, "{}", outcome.card);
    assert_eq!(repo.read("src/other.rs"), OTHER, "never written blind");
    let retry = prompt(&kit, 3);
    assert!(
        retry.contains("you have not seen the current `src/other.rs`"),
        "{retry}"
    );
    assert!(
        retry.contains("=== src/other.rs ==="),
        "the file is shown for the retry"
    );
}

#[tokio::test]
async fn a_blocking_question_goes_back_to_the_ticket() {
    let repo = Repo::new("question", Some(LIB));
    let question = serde_json::json!({
        "restatement": "Rate limit logins.",
        "blocking_question": "Per IP or per account?",
        "steps": []
    })
    .to_string();
    let kit = kit(&repo, &[RECON, &question]);
    let (outcome, _) = run(&kit, &mode(2), None).await;

    assert!(matches!(blocked_by(&outcome), EscalationTrigger::AmbiguousRequirements));
    assert!(outcome.escalation.unwrap().reason.contains("Per IP or per account?"));
    assert_eq!(repo.read("src/lib.rs"), LIB);
}

#[tokio::test]
async fn no_verification_commands_means_no_run() {
    let repo = Repo::new("nocommands", None);
    let kit = kit(&repo, &[]);
    let (outcome, _) = run(&kit, &DevelopmentMode::new(), None).await;

    assert!(matches!(blocked_by(&outcome), EscalationTrigger::MissingAccess));
    assert!(kit.llm.requests().is_empty());
}

#[tokio::test]
async fn thin_tickets_fail_preflight() {
    let repo = Repo::new("thin", Some(LIB));
    let kit = kit(&repo, &[]);
    let mut task = sample_task("PROJ-42", "Fix login");
    task.description = "asap".into();
    task.acceptance_criteria.clear();
    let ctx = context(&kit, task, None).await;
    let Err(RoninError::Escalation(e)) = mode(2).preflight(&ctx).await else {
        panic!("expected an escalation");
    };
    assert!(matches!(e.trigger, Some(EscalationTrigger::AmbiguousRequirements)));
}

#[test]
fn registry_knows_development() {
    assert_eq!(mode_for(ModeKind::Development).unwrap().kind(), ModeKind::Development);
}
