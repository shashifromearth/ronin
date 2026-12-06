//! The coding-agent engine (`engine = "<agent>"`): a scripted agent edits a real Cargo crate, and
//! Ronin checks the result with real `cargo` runs, the mode contract and the escalation rules,
//! sends its findings back, and packages the change. No Ronin model is called.

use std::path::PathBuf;
use std::sync::Arc;

use ronin_core::artifact::ArtifactKind;
use ronin_core::budget::Budget;
use ronin_core::context::RunContext;
use ronin_core::mock::{AgentTurn, MockKit, MockScm, sample_task};
use ronin_core::repo::ScmKind;
use ronin_core::report::{EscalationTrigger, TerminatorStatus};
use ronin_core::run::Run;
use ronin_core::traits::mode::{AgentMode, ModeOutcome};
use ronin_core::traits::scm::{DiffStat, FileChange, FileChangeKind, PrState};
use ronin_core::traits::store::{ArtifactFilter, ArtifactStore, RunStore};
use ronin_core::traits::workspace::CommandSpec;
use ronin_modes::{DevelopmentConfig, DevelopmentMode, ProjectCommands};
use serde_json::{Value, json};

const LIB: &str = "/// Failed login attempts allowed per minute. The ticket says 5.
pub fn limit() -> u32 {
    10
}
";
const FIXED: &str = "/// Failed login attempts allowed per minute.
pub fn limit() -> u32 {
    5
}
";
const TEST_FILE: &str = "tests/limit.rs";
const TEST: &str = "#[test]\nfn limit_is_five() {\n    assert_eq!(api::limit(), 5);\n}\n";

struct Repo {
    root: PathBuf,
}

impl Repo {
    fn new(name: &str) -> Self {
        let root = std::env::temp_dir()
            .join("ronin-agent-engine-tests")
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
        std::fs::write(
            dir.join("AGENTS.md"),
            "Keep functions small. Run cargo test before finishing.\n",
        )
        .unwrap();
        std::fs::write(dir.join("CLAUDE.md"), "Claude-specific notes.\n").unwrap();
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

fn mode(mode: DevelopmentMode) -> DevelopmentMode {
    mode.with_config(DevelopmentConfig {
        commands: Some(ProjectCommands {
            check: vec![CommandSpec::parse("cargo check --offline --quiet --all-targets").unwrap()],
            test: vec![CommandSpec::parse("cargo test --offline --quiet").unwrap()],
            ..Default::default()
        }),
        max_fix_attempts: 1,
        engine: Some("mock_agent".into()),
        ..Default::default()
    })
}

fn diff(files: &[(&str, FileChangeKind)]) -> DiffStat {
    DiffStat {
        files: files
            .iter()
            .map(|(path, kind)| FileChange {
                path: (*path).into(),
                kind: *kind,
                insertions: 3,
                deletions: 1,
            })
            .collect(),
    }
}

/// `diffs`: what the worktree diff shows after each agent turn, in order.
fn kit(repo: &Repo, turns: Vec<AgentTurn>, diffs: &[&[(&str, FileChangeKind)]]) -> MockKit {
    let mut kit = MockKit::new();
    kit.scm = Arc::new(MockScm::new(ScmKind::GitHub).with_root(&repo.root));
    for d in diffs {
        kit.scm.queue_diff(diff(d));
    }
    for turn in turns {
        kit.agent.push(turn);
    }
    kit
}

fn report(kind: &str, subject: &str, bug: &str) -> Value {
    json!({
        "summary": "Lowered the failed-login limit to 5 per minute.",
        "commit": { "type": kind, "scope": "auth", "subject": subject },
        "risks": ["clients retrying fast will see 429 sooner"],
        "bug": bug, "memory_refs": [], "disagreement": ""
    })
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

const CHANGED: &[(&str, FileChangeKind)] = &[
    ("src/lib.rs", FileChangeKind::Modified),
    (TEST_FILE, FileChangeKind::Added),
];

#[tokio::test]
async fn an_agent_makes_the_change_and_ronin_verifies_commits_and_opens_the_pr() {
    let repo = Repo::new("dev");
    // First attempt does not compile; Ronin's own verification catches it and sends it back.
    let broken = AgentTurn::success(
        &[("src/lib.rs", "pub fn limit() -> u32 { five }\n"), (TEST_FILE, TEST)],
        report("feat", "make the login limit five", ""),
    );
    let fixed = AgentTurn::success(
        &[("src/lib.rs", FIXED)],
        report("feat", "make the login limit five", ""),
    );
    let kit = kit(&repo, vec![broken, fixed], &[CHANGED, CHANGED]);
    let (outcome, ctx) = run(&kit, &mode(DevelopmentMode::new())).await;

    assert_eq!(outcome.status, TerminatorStatus::Success, "{}", outcome.card);
    assert!(
        kit.llm.requests().is_empty(),
        "no Ronin model call with an agent engine"
    );
    let tasks = kit.agent.tasks();
    assert_eq!(tasks.len(), 2);
    let first = &tasks[0];
    assert!(first.prompt.contains("Failed-login limit should be 5"));
    assert!(
        first.prompt.contains("=== AGENTS.md ===\nKeep functions small."),
        "the team's instructions"
    );
    assert!(
        first.prompt.contains("CLAUDE.md"),
        "an agent that does not read it itself gets CLAUDE.md"
    );
    assert!(first.rules.contains("Never run git commit, git push"));
    assert_eq!(first.report_schema["additionalProperties"], false);
    assert!(
        first
            .allowed_commands
            .iter()
            .any(|c| c.to_string() == "cargo test --offline --quiet")
    );
    assert!(
        tasks[1].prompt.contains("Ronin checked your previous attempt") && tasks[1].prompt.contains("failed"),
        "the failing check goes back to the agent: {}",
        tasks[1].prompt
    );

    assert!(repo.read("src/lib.rs").contains("    5\n"));
    let commits = kit.scm.commits();
    assert!(
        commits[0].starts_with("feat(auth): make the login limit five"),
        "{}",
        commits[0]
    );
    let prs = kit.scm.pull_requests();
    assert_eq!(prs.len(), 1);
    assert_eq!(prs[0].state, PrState::Draft);
    assert!(
        prs[0].body.contains("Change made by mock_agent, checked by Ronin"),
        "{}",
        prs[0].body
    );
    assert!(
        outcome
            .card
            .proof
            .iter()
            .any(|p| p.starts_with("mock_agent implement-1: `success`")),
        "{}",
        outcome.card
    );
    assert!(outcome.card.proof.iter().any(|p| p.contains("AGENTS.md")));
    assert!(outcome.card.risks.iter().any(|r| r.contains("429 sooner")));
    let names = artifact_names(&kit, &ctx).await;
    assert!(names.contains(&(ArtifactKind::RunLog, "agent-implement-0.md".into())));
    assert!(names.contains(&(ArtifactKind::TestReport, "verification.txt".into())));
    assert!(
        ctx.usage().cost.dollars() >= 0.1,
        "both agent runs are charged to the run"
    );
}

#[tokio::test]
async fn tester_changes_outside_tests_are_sent_back_to_the_agent() {
    let repo = Repo::new("tester");
    let sneaky = AgentTurn::success(
        &[("src/lib.rs", FIXED), (TEST_FILE, TEST)],
        report("test", "cover the limit", ""),
    );
    let honest = AgentTurn::success(
        &[
            ("src/lib.rs", LIB),
            (
                TEST_FILE,
                "#[test]\nfn limit_is_positive() {\n    assert!(api::limit() > 0);\n}\n",
            ),
        ],
        report("test", "cover the login limit", ""),
    );
    let kit = kit(
        &repo,
        vec![sneaky, honest],
        &[CHANGED, &[(TEST_FILE, FileChangeKind::Added)]],
    );
    let (outcome, _ctx) = run(&kit, &mode(DevelopmentMode::tester())).await;

    assert_eq!(outcome.status, TerminatorStatus::Success, "{}", outcome.card);
    let tasks = kit.agent.tasks();
    assert!(tasks[0].rules.contains("Tester mode"));
    assert!(
        tasks[1]
            .prompt
            .contains("`src/lib.rs` is outside what tester mode may change"),
        "{}",
        tasks[1].prompt
    );
    assert!(kit.scm.commits()[0].starts_with("test(auth): cover the login limit"));
}

#[tokio::test]
async fn a_bug_the_tester_agent_reports_stops_the_run() {
    let repo = Repo::new("tester-bug");
    let turn = AgentTurn::success(
        &[(TEST_FILE, TEST)],
        report("test", "cover the limit", "limit() returns 10, the docs say 5"),
    );
    let kit = kit(&repo, vec![turn], &[&[(TEST_FILE, FileChangeKind::Added)]]);
    let (outcome, ctx) = run(&kit, &mode(DevelopmentMode::tester())).await;

    assert_eq!(outcome.status, TerminatorStatus::Blocked, "{}", outcome.card);
    assert!(kit.scm.commits().is_empty());
    assert!(
        artifact_names(&kit, &ctx)
            .await
            .contains(&(ArtifactKind::TestReport, "bug-found.md".into()))
    );
}

#[tokio::test]
async fn bug_fix_with_an_agent_reproduces_with_tests_only_before_the_fix() {
    let repo = Repo::new("bugfix");
    let repro = AgentTurn::success(&[(TEST_FILE, TEST)], report("test", "reproduce", ""));
    let fix = AgentTurn::success(&[("src/lib.rs", FIXED)], report("fix", "make the login limit five", ""));
    let kit = kit(
        &repo,
        vec![repro, fix],
        &[&[(TEST_FILE, FileChangeKind::Added)], CHANGED],
    );
    let (outcome, ctx) = run(&kit, &mode(DevelopmentMode::bug_fix())).await;

    assert_eq!(outcome.status, TerminatorStatus::Success, "{}", outcome.card);
    let tasks = kit.agent.tasks();
    assert!(tasks[0].prompt.contains("phase 1 of 2") && tasks[0].prompt.contains("test files only"));
    assert!(tasks[1].prompt.contains("phase 2 of 2"));
    assert!(
        tasks[1].prompt.contains("The failing regression test") && tasks[1].prompt.contains("limit_is_five"),
        "{}",
        tasks[1].prompt
    );
    assert!(
        outcome
            .card
            .done
            .iter()
            .any(|d| d.starts_with("Reproduced: `cargo test")),
        "{}",
        outcome.card
    );
    assert!(kit.scm.commits()[0].starts_with("fix(auth): make the login limit five"));
    assert!(
        artifact_names(&kit, &ctx)
            .await
            .contains(&(ArtifactKind::TestReport, "reproduction.txt".into()))
    );
}

#[tokio::test]
async fn a_bug_fix_reproduction_that_touches_code_or_passes_is_refused() {
    let repo = Repo::new("bugfix-refused");
    // Changes code while "reproducing", then writes a test that passes on the current code.
    let sneaky = AgentTurn::success(&[(TEST_FILE, TEST), ("src/lib.rs", FIXED)], report("test", "r", ""));
    let passing = AgentTurn::success(
        &[
            ("src/lib.rs", LIB),
            (
                TEST_FILE,
                "#[test]\nfn limit_is_ten() {\n    assert_eq!(api::limit(), 10);\n}\n",
            ),
        ],
        report("test", "r", ""),
    );
    let kit = kit(
        &repo,
        vec![sneaky, passing],
        &[CHANGED, &[(TEST_FILE, FileChangeKind::Added)]],
    );
    let (outcome, _ctx) = run(&kit, &mode(DevelopmentMode::bug_fix())).await;

    assert_eq!(outcome.status, TerminatorStatus::Blocked, "{}", outcome.card);
    let tasks = kit.agent.tasks();
    assert_eq!(tasks.len(), 2, "no fix phase without a reproduction");
    assert!(
        tasks[1].prompt.contains("`src/lib.rs` is not a test file"),
        "{}",
        tasks[1].prompt
    );
    assert!(kit.scm.commits().is_empty());
}

#[tokio::test]
async fn an_agent_change_in_a_sensitive_area_escalates() {
    let repo = Repo::new("sensitive");
    let turn = AgentTurn::success(
        &[
            ("src/lib.rs", FIXED),
            ("migrations/0002_limits.sql", "ALTER TABLE x;\n"),
        ],
        report("feat", "make the login limit five", ""),
    );
    let kit = kit(
        &repo,
        vec![turn],
        &[&[
            ("src/lib.rs", FileChangeKind::Modified),
            ("migrations/0002_limits.sql", FileChangeKind::Added),
        ]],
    );
    let (outcome, _ctx) = run(&kit, &mode(DevelopmentMode::new())).await;

    assert_eq!(outcome.status, TerminatorStatus::Blocked, "{}", outcome.card);
    assert!(kit.scm.commits().is_empty());
    let escalation = outcome.escalation.expect("an escalation");
    assert!(
        matches!(escalation.trigger, Some(EscalationTrigger::SensitiveChange { .. })),
        "{escalation:?}"
    );
}

#[tokio::test]
async fn an_unknown_engine_is_refused_before_any_work() {
    let repo = Repo::new("unknown");
    let kit = kit(&repo, Vec::new(), &[]);
    let mode = DevelopmentMode::new().with_engine("no_such_agent");
    let task = sample_task("PROJ-42", "Failed-login limit should be 5");
    let run = Run::new(&task, mode.kind(), Budget::default());
    let ctx = RunContext::open(run, task, Arc::new(kit.services())).await.unwrap();
    let err = mode.preflight(&ctx).await.unwrap_err().to_string();
    assert!(err.contains("no_such_agent"), "{err}");
}

#[tokio::test]
async fn the_task_timeline_shows_what_the_agent_and_ronin_did() {
    use ronin_core::timeline::{self, EventKind, EventStatus, HistoryQuery, Outcome, Phase};
    use ronin_core::traits::store::TaskStore;

    let repo = Repo::new("timeline");
    let broken = AgentTurn::success(
        &[("src/lib.rs", "pub fn limit() -> u32 { five }\n"), (TEST_FILE, TEST)],
        report("feat", "make the login limit five", ""),
    );
    let fixed = AgentTurn::success(
        &[("src/lib.rs", FIXED)],
        report("feat", "make the login limit five", ""),
    );
    let kit = kit(&repo, vec![broken, fixed], &[CHANGED, CHANGED]);
    let (outcome, ctx) = run(&kit, &mode(DevelopmentMode::new())).await;
    assert_eq!(outcome.status, TerminatorStatus::Success, "{}", outcome.card);
    kit.store.upsert_task(ctx.task()).await.unwrap();

    let t = timeline::task_timeline(&*kit.store, ctx.task()).await.unwrap();
    assert_eq!(t.task.key, "PROJ-42");
    assert_eq!(t.runs.len(), 1);
    let titles: Vec<&str> = t.events.iter().map(|e| e.title.as_str()).collect();
    for wanted in [
        "Queued a development run",
        "Ran the project's checks on the untouched branch",
        "Coding agent made the change (attempt 1)",
        "Coding agent made the change (attempt 2)",
        "Ran `cargo test --offline --quiet`",
        "Recorded the verification results",
        "Committed the change",
        "Opened draft PR #1",
    ] {
        assert!(titles.contains(&wanted), "missing {wanted:?} in {titles:#?}");
    }
    // The first attempt did not compile: its check is on the timeline as a failure.
    assert!(
        t.events
            .iter()
            .any(|e| e.kind == EventKind::Command && e.status == EventStatus::Failed),
        "{titles:#?}"
    );
    assert!(
        t.events
            .iter()
            .any(|e| e.kind == EventKind::Agent && e.title.starts_with("mock_agent finished"))
    );
    let verification = t
        .events
        .iter()
        .find(|e| e.detail == "verification.json")
        .expect("the structured test report");
    assert!(verification.link.as_deref().is_some_and(|l| l.starts_with("art_")));
    let phases: Vec<Phase> = t.runs[0].phases.iter().map(|p| p.phase).collect();
    for wanted in [Phase::Prepare, Phase::Implement, Phase::Test, Phase::Deliver] {
        assert!(phases.contains(&wanted), "missing {wanted} in {phases:?}");
    }
    let pr = t.runs[0].pr.as_ref().expect("the PR");
    assert_eq!(pr.state, "draft");
    assert!(t.events.windows(2).all(|w| w[0].at <= w[1].at), "oldest first");

    // The history lists it, and its filters narrow.
    let rows = timeline::history(&*kit.store, &HistoryQuery::default()).await.unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].task.key, "PROJ-42");
    assert_eq!(rows[0].pr.as_ref().map(|p| p.number), Some(1));
    let none = timeline::history(
        &*kit.store,
        &HistoryQuery {
            outcome: Some(Outcome::Merged),
            ..HistoryQuery::default()
        },
    )
    .await
    .unwrap();
    assert!(none.is_empty());
    let found = timeline::history(
        &*kit.store,
        &HistoryQuery {
            text: Some("failed-LOGIN".into()),
            ..HistoryQuery::default()
        },
    )
    .await
    .unwrap();
    assert_eq!(found.len(), 1);
    assert_eq!(
        timeline::find_task(&*kit.store, "proj-42").await.unwrap().id,
        ctx.task().id
    );
}
