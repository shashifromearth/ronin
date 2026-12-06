//! BugFix, Tester and Docs end to end: the Development loop under their own contracts, on a real
//! Cargo crate with real `cargo` checks, scripted model replies and the mock SCM.

use std::path::PathBuf;
use std::sync::Arc;

use ronin_core::artifact::ArtifactKind;
use ronin_core::budget::Budget;
use ronin_core::context::RunContext;
use ronin_core::mock::{MockKit, MockLlm, MockScm, sample_task};
use ronin_core::mode::Capability;
use ronin_core::repo::ScmKind;
use ronin_core::report::{EscalationTrigger, TerminatorStatus};
use ronin_core::run::Run;
use ronin_core::traits::mode::{AgentMode, ModeOutcome};
use ronin_core::traits::scm::{DiffStat, FileChange, FileChangeKind};
use ronin_core::traits::store::{ArtifactFilter, ArtifactStore, RunStore};
use ronin_core::traits::workspace::CommandSpec;
use ronin_modes::{DevelopmentConfig, DevelopmentMode, ProjectCommands};
use serde_json::json;

const LIB: &str = "/// Failed login attempts allowed per minute. The ticket says 5.
pub fn limit() -> u32 {
    10
}
";

struct Repo {
    root: PathBuf,
}

impl Repo {
    fn new(name: &str) -> Self {
        let root = std::env::temp_dir()
            .join("ronin-change-mode-tests")
            .join(format!("{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let dir = root.join("api").join("PROJ-42");
        std::fs::create_dir_all(dir.join("src")).unwrap();
        std::fs::write(
            dir.join("Cargo.toml"),
            "[package]\nname = \"api\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[workspace]\n",
        )
        .unwrap();
        std::fs::write(dir.join("src/lib.rs"), LIB).unwrap();
        Self { root }
    }

    fn read(&self, path: &str) -> String {
        std::fs::read_to_string(self.root.join("api").join("PROJ-42").join(path)).unwrap()
    }
}

impl Drop for Repo {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

fn mode(mode: DevelopmentMode, attempts: u32, coverage: bool) -> DevelopmentMode {
    let mut commands = ProjectCommands {
        check: vec![CommandSpec::parse("cargo check --offline --quiet --all-targets").unwrap()],
        test: vec![CommandSpec::parse("cargo test --offline --quiet").unwrap()],
        ..Default::default()
    };
    if coverage {
        // Stands in for a coverage tool: any command whose output is attached.
        commands.coverage = vec![CommandSpec::parse("cargo --version").unwrap()];
    }
    mode.with_config(DevelopmentConfig {
        commands: Some(commands),
        max_fix_attempts: attempts,
        ..Default::default()
    })
}

fn kit(repo: &Repo, script: &[&str], diff: &[(&str, FileChangeKind)]) -> MockKit {
    let mut kit = MockKit::new();
    kit.llm = Arc::new(MockLlm::with_script(script.iter().copied()));
    kit.scm = Arc::new(MockScm::new(ScmKind::GitHub).with_root(&repo.root));
    kit.scm.set_diff(DiffStat {
        files: diff
            .iter()
            .map(|(path, kind)| FileChange {
                path: (*path).into(),
                kind: *kind,
                insertions: 3,
                deletions: 1,
            })
            .collect(),
    });
    kit
}

async fn run(kit: &MockKit, mode: &DevelopmentMode) -> (ModeOutcome, RunContext) {
    let task = sample_task("PROJ-42", "Failed-login limit should be 5");
    let run = Run::new(&task, mode.kind(), Budget::default());
    kit.store.insert_run(&run).await.unwrap();
    let mut ctx = RunContext::open(run, task, Arc::new(kit.services())).await.unwrap();
    mode.preflight(&ctx).await.unwrap();
    let outcome = mode.execute(&mut ctx).await.unwrap();
    (outcome, ctx)
}

fn prompt(kit: &MockKit, index: usize) -> String {
    kit.llm.requests()[index]
        .messages
        .iter()
        .map(|m| m.content.clone())
        .collect::<Vec<_>>()
        .join("\n")
}

async fn artifact_names(kit: &MockKit, ctx: &RunContext) -> Vec<(ArtifactKind, String)> {
    kit.store
        .list_artifacts(&ArtifactFilter {
            run_id: Some(ctx.run().id),
            ..Default::default()
        })
        .await
        .unwrap()
        .into_iter()
        .map(|a| (a.kind, a.name))
        .collect()
}

const RECON: &str = r#"{"files": ["src/lib.rs"], "search": []}"#;

fn plan(steps: &[(&str, &[&str])], commit_type: &str) -> String {
    let steps: Vec<_> = steps
        .iter()
        .map(|(title, files)| json!({ "title": title, "files": files, "verification": "cargo test" }))
        .collect();
    json!({
        "restatement": "Make the failed-login limit 5 per minute.",
        "acceptance_criteria": ["returns 429 after 5 failed attempts per minute"],
        "unknowns": [], "blocking_question": "", "steps": steps,
        "commit": { "type": commit_type, "scope": "auth", "subject": "make the login limit five" },
        "risks": [], "memory_refs": [], "disagreement": ""
    })
    .to_string()
}

fn edits(edits: &[(&str, &str, &str)], bug: &str) -> String {
    let edits: Vec<_> = edits
        .iter()
        .map(|(path, find, replace)| json!({ "path": path, "find": find, "replace": replace }))
        .collect();
    json!({ "edits": edits, "note": "", "bug": bug }).to_string()
}

const TEST_FILE: &str = "tests/limit.rs";

#[tokio::test]
async fn bug_fix_reproduces_with_a_failing_test_before_fixing() {
    let repo = Repo::new("bugfix");
    let plan = plan(
        &[
            ("Add a regression test", &[TEST_FILE]),
            ("Lower the limit to 5", &["src/lib.rs"]),
        ],
        "feat",
    );
    // Attempt 1 sneaks in a code change and writes a test that passes: neither reproduces.
    let repro_1 = edits(
        &[
            (
                TEST_FILE,
                "",
                "#[test]\nfn limit_is_five() {\n    assert_eq!(api::limit(), 10);\n}\n",
            ),
            ("src/lib.rs", "    10\n", "    5\n"),
        ],
        "",
    );
    let repro_2 = edits(
        &[(
            TEST_FILE,
            "assert_eq!(api::limit(), 10);",
            "assert_eq!(api::limit(), 5);",
        )],
        "",
    );
    let fix = edits(&[("src/lib.rs", "    10\n", "    5\n")], "");
    let kit = kit(
        &repo,
        &[RECON, &plan, &repro_1, &repro_2, &fix],
        &[
            ("src/lib.rs", FileChangeKind::Modified),
            (TEST_FILE, FileChangeKind::Added),
        ],
    );
    let (outcome, ctx) = run(&kit, &mode(DevelopmentMode::bug_fix(), 2, false)).await;

    assert_eq!(outcome.status, TerminatorStatus::Success, "{}", outcome.card);
    assert!(
        prompt(&kit, 3).contains("`src/lib.rs` is not a test file"),
        "code edits are refused while reproducing"
    );
    assert!(prompt(&kit, 0).contains("BugFix mode"), "the role is BugFix's");
    assert!(
        prompt(&kit, 1).contains("FAILS on the current code"),
        "the plan rules are BugFix's"
    );
    assert!(
        outcome
            .card
            .done
            .iter()
            .any(|d| d.starts_with("Reproduced: `cargo test --offline --quiet` fails")),
        "{}",
        outcome.card
    );
    assert!(repo.read("src/lib.rs").contains("    5\n"));
    assert!(repo.read(TEST_FILE).contains("assert_eq!(api::limit(), 5)"));
    let commits = kit.scm.commits();
    assert!(
        commits[0].starts_with("fix(auth): make the login limit five"),
        "{}",
        commits[0]
    );
    let pr = &kit.scm.pull_requests()[0];
    assert!(pr.is_draft());
    let names = artifact_names(&kit, &ctx).await;
    assert!(
        names.contains(&(ArtifactKind::TestReport, "reproduction.txt".into())),
        "{names:?}"
    );
}

#[tokio::test]
async fn bug_fix_stops_when_it_cannot_reproduce() {
    let repo = Repo::new("bugfix-no-repro");
    let plan = plan(&[("Add a regression test and fix", &[TEST_FILE, "src/lib.rs"])], "fix");
    let passing = edits(
        &[(
            TEST_FILE,
            "",
            "#[test]\nfn limit_exists() {\n    assert!(api::limit() > 0);\n}\n",
        )],
        "",
    );
    let kit = kit(&repo, &[RECON, &plan, &passing], &[]);
    let (outcome, _ctx) = run(&kit, &mode(DevelopmentMode::bug_fix(), 0, false)).await;

    assert_eq!(outcome.status, TerminatorStatus::Blocked, "{}", outcome.card);
    let trigger = outcome.escalation.as_ref().and_then(|e| e.trigger.clone());
    assert_eq!(trigger, Some(EscalationTrigger::AmbiguousRequirements));
    assert!(
        outcome.card.to_string().contains("could not reproduce"),
        "{}",
        outcome.card
    );
    assert_eq!(repo.read("src/lib.rs"), LIB, "no fix without a reproduction");
    assert!(kit.scm.commits().is_empty());
    // A one-step plan was split: the reproduction got the test file, the fix the code.
    assert!(prompt(&kit, 2).contains("Implement step 1 only: Add a regression test that reproduces the bug"));
}

#[tokio::test]
async fn tester_writes_tests_only_and_reports_coverage() {
    let repo = Repo::new("tester");
    let plan = plan(&[("Pin the limit with a test", &[TEST_FILE])], "feat");
    let first = edits(
        &[
            (
                TEST_FILE,
                "",
                "#[test]\nfn limit_is_bounded() {\n    assert!(api::limit() <= 10);\n}\n",
            ),
            ("src/lib.rs", "    10\n", "    5\n"),
        ],
        "",
    );
    let second = edits(&[], "");
    let kit = kit(
        &repo,
        &[RECON, &plan, &first, &second],
        &[(TEST_FILE, FileChangeKind::Added)],
    );
    let (outcome, ctx) = run(&kit, &mode(DevelopmentMode::tester(), 2, true)).await;

    assert_eq!(outcome.status, TerminatorStatus::Success, "{}", outcome.card);
    assert_eq!(repo.read("src/lib.rs"), LIB, "Tester cannot touch production code");
    assert!(
        prompt(&kit, 3).contains("`src/lib.rs`"),
        "the refusal is fed back: {}",
        prompt(&kit, 3)
    );
    assert!(
        kit.scm.commits()[0].starts_with("test(auth): "),
        "{}",
        kit.scm.commits()[0]
    );
    assert!(
        outcome
            .card
            .proof
            .iter()
            .any(|p| p.starts_with("coverage `cargo --version`")),
        "{}",
        outcome.card
    );
    let names = artifact_names(&kit, &ctx).await;
    assert!(
        names.contains(&(ArtifactKind::TestReport, "coverage.txt".into())),
        "{names:?}"
    );
}

#[tokio::test]
async fn tester_stops_and_hands_over_a_real_bug() {
    let repo = Repo::new("tester-bug");
    let plan = plan(&[("Test the limit against the ticket", &[TEST_FILE])], "test");
    let found = edits(
        &[],
        "src/lib.rs limit() returns 10; the ticket requires 5 attempts per minute",
    );
    let kit = kit(&repo, &[RECON, &plan, &found], &[]);
    let (outcome, ctx) = run(&kit, &mode(DevelopmentMode::tester(), 2, false)).await;

    assert_eq!(outcome.status, TerminatorStatus::Blocked, "{}", outcome.card);
    let trigger = outcome.escalation.as_ref().and_then(|e| e.trigger.clone());
    assert_eq!(
        trigger,
        Some(EscalationTrigger::OutOfContract {
            capability: Capability::WriteCode
        })
    );
    assert!(outcome.card.next.contains("--mode bug_fix"), "{}", outcome.card);
    assert!(kit.scm.commits().is_empty());
    let names = artifact_names(&kit, &ctx).await;
    assert!(
        names.contains(&(ArtifactKind::TestReport, "bug-found.md".into())),
        "{names:?}"
    );
}

#[tokio::test]
async fn docs_changes_documentation_only() {
    let repo = Repo::new("docs");
    let plan = plan(&[("Document the limit", &["README.md"])], "feat");
    let first = edits(
        &[
            (
                "README.md",
                "",
                "# api\n\nFailed logins are limited to 10 per minute.\n",
            ),
            ("src/lib.rs", "/// Failed login", "/// Failed (documented) login"),
        ],
        "",
    );
    let second = edits(&[], "");
    let kit = kit(
        &repo,
        &[RECON, &plan, &first, &second],
        &[("README.md", FileChangeKind::Added)],
    );
    let (outcome, _ctx) = run(&kit, &mode(DevelopmentMode::docs(), 1, false)).await;

    assert_eq!(outcome.status, TerminatorStatus::Success, "{}", outcome.card);
    assert_eq!(repo.read("src/lib.rs"), LIB, "doc comments are code: Docs leaves them");
    assert!(repo.read("README.md").contains("limited to 10 per minute"));
    assert!(
        kit.scm.commits()[0].starts_with("docs(auth): "),
        "{}",
        kit.scm.commits()[0]
    );
    assert!(prompt(&kit, 0).contains("Docs mode"));
}

#[tokio::test]
async fn a_change_outside_the_contract_is_refused_at_commit() {
    // Whatever the edits did, the commit checks the real diff: Docs may not ship code.
    let repo = Repo::new("docs-diff");
    let plan = plan(&[("Document the limit", &["README.md"])], "docs");
    let edit = edits(&[("README.md", "", "# api\n")], "");
    let kit = kit(
        &repo,
        &[RECON, &plan, &edit],
        &[("src/lib.rs", FileChangeKind::Modified)],
    );
    let (outcome, _ctx) = run(&kit, &mode(DevelopmentMode::docs(), 0, false)).await;
    assert_eq!(outcome.status, TerminatorStatus::Blocked, "{}", outcome.card);
    assert!(matches!(
        outcome.escalation.as_ref().and_then(|e| e.trigger.clone()),
        Some(EscalationTrigger::OutOfContract { .. })
    ));
    assert!(kit.scm.commits().is_empty());
}

#[tokio::test]
async fn a_lockfile_regenerated_by_the_build_is_left_out_of_a_docs_commit() {
    // `cargo check` rewrites Cargo.lock; Docs may not commit it, but that must not block the run.
    let repo = Repo::new("docs-lock");
    let plan = plan(&[("Document the limit", &["README.md"])], "docs");
    let edit = edits(&[("README.md", "", "# api\n")], "");
    let kit = kit(
        &repo,
        &[RECON, &plan, &edit],
        &[
            ("README.md", FileChangeKind::Added),
            ("Cargo.lock", FileChangeKind::Modified),
        ],
    );
    let (outcome, _ctx) = run(&kit, &mode(DevelopmentMode::docs(), 0, false)).await;
    assert_eq!(outcome.status, TerminatorStatus::Success, "{}", outcome.card);
    assert_eq!(kit.scm.commit_paths(), vec![vec!["README.md".to_string()]]);
}

#[tokio::test]
async fn a_lockfile_alone_is_not_committed_by_a_test_only_mode() {
    let repo = Repo::new("tester-lock");
    let plan = plan(&[("Cover the limit", &["tests/limit.rs"])], "test");
    let edit = edits(&[("tests/limit.rs", "", "#[test]\nfn t() {}\n")], "");
    let kit = kit(
        &repo,
        &[RECON, &plan, &edit],
        &[("Cargo.lock", FileChangeKind::Modified)],
    );
    let (outcome, _ctx) = run(&kit, &mode(DevelopmentMode::tester(), 0, false)).await;
    assert_eq!(outcome.status, TerminatorStatus::Blocked, "{}", outcome.card);
    assert!(outcome.card.to_string().contains("Cargo.lock"), "{}", outcome.card);
    assert!(
        kit.scm.commits().is_empty(),
        "empty paths would have staged the lockfile"
    );
}
