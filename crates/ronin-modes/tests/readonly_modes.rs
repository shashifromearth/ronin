//! Analysis, Review and Triage end to end through `RunContext`: scripted model replies, files on
//! disk for the worktree, the mock SCM, tracker and comment channels. None of them may write.

use std::path::PathBuf;
use std::sync::Arc;

use ronin_core::artifact::ArtifactKind;
use ronin_core::budget::Budget;
use ronin_core::context::RunContext;
use ronin_core::draft::{ChannelKind, DraftStatus};
use ronin_core::memory::MemoryKind;
use ronin_core::mock::{MockComm, MockKit, MockLlm, MockScm, sample_task};
use ronin_core::repo::{RepoRef, ScmKind};
use ronin_core::report::{EscalationTrigger, TerminatorStatus};
use ronin_core::run::Run;
use ronin_core::task::Task;
use ronin_core::traits::mode::{AgentMode, ModeOutcome};
use ronin_core::traits::scm::{FileChurn, PrState};
use ronin_core::traits::store::{ArtifactFilter, ArtifactStore, DraftFilter, DraftStore, RunStore, TaskStore};
use ronin_modes::{AnalysisMode, ReviewMode, Route, TriageConfig, TriageMode};
use serde_json::json;

struct Tree {
    root: PathBuf,
}

impl Tree {
    fn new(name: &str) -> Self {
        let root = std::env::temp_dir()
            .join("ronin-readonly-tests")
            .join(format!("{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let dir = root.join("api").join("PROJ-42");
        std::fs::create_dir_all(dir.join("src")).unwrap();
        std::fs::write(
            dir.join("Cargo.toml"),
            "[package]\nname = \"api\"\n\n[dependencies]\nserde = \"1\"\n",
        )
        .unwrap();
        std::fs::write(dir.join("src/lib.rs"), "pub mod auth;\n").unwrap();
        std::fs::write(dir.join("src/auth.rs"), "pub fn limit() -> u32 { 10 }\n").unwrap();
        Self { root }
    }
}

impl Drop for Tree {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

fn kit(root: &Tree, script: &[&str]) -> MockKit {
    let mut kit = MockKit::new();
    kit.llm = Arc::new(MockLlm::with_script(script.iter().copied()));
    kit.scm = Arc::new(MockScm::new(ScmKind::GitHub).with_root(&root.root));
    kit
}

async fn run(
    kit: &MockKit,
    extra: Vec<Arc<MockComm>>,
    mode: &dyn AgentMode,
    task: Task,
    ask: Option<&str>,
) -> (ModeOutcome, RunContext) {
    let mut run = Run::new(&task, mode.kind(), Budget::default());
    if let Some(ask) = ask {
        run = run.with_ask(ask);
    }
    kit.store.insert_run(&run).await.unwrap();
    let mut services = kit.services();
    for channel in extra {
        services = services.with_channel(channel);
    }
    let mut ctx = RunContext::open(run, task, Arc::new(services)).await.unwrap();
    mode.preflight(&ctx).await.unwrap();
    let outcome = mode.execute(&mut ctx).await.unwrap();
    (outcome, ctx)
}

async fn artifacts(kit: &MockKit, ctx: &RunContext) -> Vec<(ArtifactKind, String, String)> {
    kit.store
        .list_artifacts(&ArtifactFilter {
            run_id: Some(ctx.run().id),
            ..Default::default()
        })
        .await
        .unwrap()
        .into_iter()
        .map(|a| {
            let body = match &a.content {
                ronin_core::artifact::ArtifactContent::Text { body } => body.clone(),
                other => format!("{other:?}"),
            };
            (a.kind, a.name, body)
        })
        .collect()
}

fn no_writes(kit: &MockKit) {
    assert!(kit.scm.commits().is_empty() && kit.scm.pushes().is_empty());
}

// ---- analysis ------------------------------------------------------------------------------

#[tokio::test]
async fn analysis_reports_grounded_risks_and_hotspots() {
    let tree = Tree::new("analysis");
    let recon = r#"{"files": ["src/auth.rs", "src/ghost.rs"], "search": []}"#;
    let report = json!({
        "summary": "The limit lives in one function with no tests.",
        "risks": [
            { "severity": "minor", "title": "Magic number", "detail": "10 is inline", "files": ["src/auth.rs"] },
            { "severity": "HIGH", "title": "No tests cover the limit", "detail": "a change ships untested", "files": ["src/auth.rs", "src/imagined.rs"] }
        ],
        "hotspots": [{ "path": "src/auth.rs", "why": "changed 7 times" }, { "path": "nope.rs", "why": "?" }],
        "dependency_impact": ["serde is the only dependency"],
        "recommendations": ["Add a test pinning the limit before changing it"],
        "open_questions": ["Is the limit per IP or per account?"]
    })
    .to_string();
    let kit = kit(&tree, &[recon, &report]);
    kit.scm.set_churn(vec![FileChurn {
        path: "src/auth.rs".into(),
        commits: 7,
    }]);
    let (outcome, ctx) = run(
        &kit,
        vec![],
        &AnalysisMode::new(),
        sample_task("PROJ-42", "Lower the limit"),
        None,
    )
    .await;

    assert_eq!(outcome.status, TerminatorStatus::Success, "{}", outcome.card);
    let card = &outcome.card;
    assert!(
        card.done[1].starts_with("Found 2 risk(s): 0 critical, 1 high"),
        "{card}"
    );
    assert_eq!(card.risks[0], "[high] No tests cover the limit", "most severe first");
    assert!(card.risks.iter().any(|r| r.contains("per IP or per account")));
    assert_eq!(card.next, "Add a test pinning the limit before changing it");
    let recon_prompt = &kit.llm.requests()[0].messages[1].content;
    assert!(
        recon_prompt.contains("src/auth.rs (7)"),
        "churn is evidence: {recon_prompt}"
    );
    let report_prompt = &kit.llm.requests()[1].messages[1].content;
    assert!(report_prompt.contains("=== Cargo.toml ===") && report_prompt.contains("=== src/auth.rs ==="));

    let arts = artifacts(&kit, &ctx).await;
    let md = &arts.iter().find(|a| a.1 == "analysis.md").expect("report").2;
    assert!(
        md.contains("- **[high] No tests cover the limit** (`src/auth.rs`)"),
        "{md}"
    );
    assert!(md.contains("2 file reference(s)"), "invented files are removed: {md}");
    assert!(kit.memory.records().iter().any(|r| r.kind == MemoryKind::Document));
    no_writes(&kit);
}

#[tokio::test]
async fn analysis_without_a_model_reports_the_evidence() {
    let tree = Tree::new("analysis-offline");
    let kit = kit(&tree, &[]);
    kit.scm.set_churn(vec![FileChurn {
        path: "src/lib.rs".into(),
        commits: 3,
    }]);
    let (outcome, ctx) = run(
        &kit,
        vec![],
        &AnalysisMode::new(),
        sample_task("PROJ-42", "Lower the limit"),
        None,
    )
    .await;
    assert_eq!(outcome.status, TerminatorStatus::Success, "{}", outcome.card);
    assert!(
        outcome.card.risks.iter().any(|r| r.contains("evidence only")),
        "{}",
        outcome.card
    );
    let md = artifacts(&kit, &ctx)
        .await
        .into_iter()
        .find(|a| a.1 == "analysis.md")
        .unwrap()
        .2;
    assert!(md.contains("`src/lib.rs`: changed in 3 commit(s)"), "{md}");
    assert!(md.contains("dependencies declared in `Cargo.toml`"), "{md}");
}

// ---- review --------------------------------------------------------------------------------

const DIFF: &str = "diff --git a/src/auth.rs b/src/auth.rs\n--- a/src/auth.rs\n+++ b/src/auth.rs\n@@ -1 +1,2 @@\n-pub fn limit() -> u32 { 10 }\n+pub fn limit() -> u32 { 5 }\n+pub const TOKEN: &str = \"sk-live-abcdefghijklmnopqrstuvwx\";\n";

fn review_reply() -> String {
    json!({
        "summary": "Lowers the limit and adds a hard-coded credential.",
        "tests_assessment": "No test covers the new limit.",
        "comments": [
            { "severity": "critical", "path": "src/auth.rs", "line": 2, "body": "A credential is committed.", "suggestion": "Read it from the environment." },
            { "severity": "nit", "path": "src/auth.rs", "line": 40, "body": "Name the constant.", "suggestion": "" },
            { "severity": "major", "path": "src/other.rs", "line": 1, "body": "Not in this diff.", "suggestion": "" }
        ]
    })
    .to_string()
}

#[tokio::test]
async fn review_drafts_validated_comments_on_the_pull_request() {
    let tree = Tree::new("review");
    let reply = review_reply();
    let kit = kit(&tree, &[&reply]);
    let repo = RepoRef::new(ScmKind::GitHub, "acme", "api");
    kit.scm.add_pull_request(MockScm::pull_request(
        &repo,
        17,
        "feature/limit",
        "Lower the limit",
        PrState::Open,
    ));
    kit.scm.set_pull_request_diff(17, DIFF);
    let comments = Arc::new(MockComm::new(ChannelKind::PrComment));
    let (outcome, ctx) = run(
        &kit,
        vec![comments.clone()],
        &ReviewMode::new(),
        sample_task("PROJ-42", "Lower the limit"),
        Some("review #17"),
    )
    .await;

    assert_eq!(outcome.status, TerminatorStatus::Success, "{}", outcome.card);
    let card = &outcome.card;
    assert!(card.done[0].starts_with("Reviewed PR #17: 1 file(s), +2/-1"), "{card}");
    assert!(card.done[1].starts_with("2 comment(s): 1 blocker"), "{card}");
    assert!(
        card.risks.iter().any(|r| r.contains("outside the diff were dropped")),
        "{card}"
    );
    assert!(card.next.contains("ronin drafts approve"), "{card}");

    let prompt = &kit.llm.requests()[0].messages[1].content;
    assert!(
        !prompt.contains("sk-live-abcdefghijklmnopqrstuvwx"),
        "the diff is redacted before the model sees it"
    );

    let drafts = kit.store.list_drafts(&DraftFilter::default()).await.unwrap();
    let draft = drafts
        .iter()
        .find(|d| d.target.channel == ChannelKind::PrComment)
        .expect("a PR comment draft");
    assert_eq!(draft.target.address, "acme/api#17");
    assert_eq!(draft.status, DraftStatus::Pending, "held for a human");
    assert!(draft.body.contains("**[blocker]** `src/auth.rs:2`"), "{}", draft.body);
    assert!(
        draft.body.contains("**[nit]** `src/auth.rs`: Name the constant"),
        "line 40 is not in the diff"
    );
    assert!(comments.sent().is_empty(), "nothing posted without approval");
    let arts = artifacts(&kit, &ctx).await;
    assert!(arts.iter().any(|a| a.0 == ArtifactKind::ReviewComments));
    no_writes(&kit);
}

#[tokio::test]
async fn review_finds_the_ticket_pr_or_a_branch_and_stops_without_one() {
    let tree = Tree::new("review-targets");
    let reply = review_reply();
    // The newest open PR that mentions the ticket.
    let kit1 = kit(&tree, &[&reply]);
    let repo = RepoRef::new(ScmKind::GitHub, "acme", "api");
    let mut pr = MockScm::pull_request(
        &repo,
        21,
        "ronin/feat/proj-42-x",
        "PROJ-42: lower the limit",
        PrState::Draft,
    );
    pr.body = "Refs PROJ-42".into();
    kit1.scm.add_pull_request(pr);
    kit1.scm.set_pull_request_diff(21, DIFF);
    let (outcome, _) = run(
        &kit1,
        vec![],
        &ReviewMode::new(),
        sample_task("PROJ-42", "Lower the limit"),
        None,
    )
    .await;
    assert!(outcome.card.done[0].starts_with("Reviewed PR #21"), "{}", outcome.card);

    // A branch named in the ask.
    let kit2 = kit(&tree, &[&reply]);
    kit2.scm.set_compare(DIFF);
    let (outcome, _) = run(
        &kit2,
        vec![],
        &ReviewMode::new(),
        sample_task("PROJ-42", "Lower the limit"),
        Some("review branch feature/limit"),
    )
    .await;
    assert!(
        outcome.card.done[0].starts_with("Reviewed branch `feature/limit` against `main`"),
        "{}",
        outcome.card
    );
    assert!(outcome.card.next.contains("no PR to comment on"));

    // Nothing to review: a question, and no tokens spent.
    let kit3 = kit(&tree, &[]);
    let (outcome, _) = run(
        &kit3,
        vec![],
        &ReviewMode::new(),
        sample_task("PROJ-42", "Lower the limit"),
        None,
    )
    .await;
    assert_eq!(outcome.status, TerminatorStatus::Blocked);
    assert_eq!(
        outcome.escalation.as_ref().and_then(|e| e.trigger.clone()),
        Some(EscalationTrigger::AmbiguousRequirements)
    );
    assert!(kit3.llm.requests().is_empty());
}

// ---- triage --------------------------------------------------------------------------------

#[tokio::test]
async fn triage_proposes_within_the_evidence_and_drafts_on_the_ticket() {
    let tree = Tree::new("triage");
    let reply = json!({
        "summary": "Brute-force protection is weaker than documented.",
        "kind": "bug", "priority": "high", "priority_reason": "security exposure",
        "labels": ["Security", "auth", "login limits"],
        "estimate": { "points": 4, "confidence": "medium", "rationale": "one function and a test" },
        "route": "identity", "route_reason": "owns login",
        "duplicates": [{ "key": "PROJ-7", "why": "same limit" }, { "key": "PROJ-999", "why": "invented" }],
        "missing_info": ["Is the limit per IP or per account?"]
    })
    .to_string();
    let kit = kit(&tree, &[&reply]);
    let task = sample_task("PROJ-42", "Login rate limit is too high");
    kit.tracker.add(task.clone());
    let mut dup = sample_task("PROJ-7", "Lower the login rate limit");
    dup.labels = vec!["auth".into(), "security".into()];
    kit.store.upsert_task(&dup).await.unwrap();
    let mut other = sample_task("PROJ-8", "Export invoices as PDF");
    other.labels = vec!["billing".into()];
    kit.store.upsert_task(&other).await.unwrap();
    let jira = Arc::new(MockComm::new(ChannelKind::JiraComment));
    let mode = TriageMode::new().with_config(TriageConfig {
        routes: vec![
            Route {
                name: "Identity".into(),
                owns: "login, sessions, SSO".into(),
            },
            Route {
                name: "Billing".into(),
                owns: "invoices".into(),
            },
        ],
        ..Default::default()
    });
    let (outcome, ctx) = run(&kit, vec![jira.clone()], &mode, task, None).await;

    assert_eq!(outcome.status, TerminatorStatus::Success, "{}", outcome.card);
    let card = &outcome.card;
    assert_eq!(
        card.done[0], "Classified PROJ-42: bug · high priority · 3 point(s) (medium confidence) · route Identity",
        "{card}"
    );
    assert!(card.risks.iter().any(|r| r == "Possible duplicate of PROJ-7"), "{card}");
    assert!(
        !card.risks.iter().any(|r| r.contains("PROJ-999")),
        "invented duplicates are dropped"
    );
    assert!(
        card.risks.iter().any(|r| r.contains("login-limits")),
        "new labels are flagged: {card}"
    );
    let prompt = &kit.llm.requests()[0].messages[1].content;
    assert!(
        prompt.contains("PROJ-7 ("),
        "the duplicate candidate is shown: {prompt}"
    );
    assert!(!prompt.contains("PROJ-8 ("), "unrelated tickets are not candidates");
    assert!(
        prompt.contains("Labels the team uses: auth, billing, security"),
        "{prompt}"
    );

    let drafts = kit.store.list_drafts(&DraftFilter::default()).await.unwrap();
    let draft = drafts
        .iter()
        .find(|d| d.target.channel == ChannelKind::JiraComment)
        .expect("a ticket comment");
    assert_eq!(draft.target.address, "PROJ-42");
    assert_eq!(draft.status, DraftStatus::Pending);
    assert!(draft.body.contains("never assigns or closes"));
    assert!(jira.sent().is_empty());
    let arts = artifacts(&kit, &ctx).await;
    assert!(arts.iter().any(|a| a.1 == "triage.md"));
    no_writes(&kit);
}
