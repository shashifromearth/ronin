//! StatusReporterMode end to end through a real `RunContext` over the mock providers.

use std::sync::Arc;

use ronin_core::RoninError;
use ronin_core::artifact::ArtifactKind;
use ronin_core::budget::Budget;
use ronin_core::context::RunContext;
use ronin_core::draft::{ChannelKind, DraftStatus, DraftTarget};
use ronin_core::memory::{MemoryKind, MemoryRecord};
use ronin_core::mock::{MockKit, MockLlm, MockScm, sample_task};
use ronin_core::mode::ModeKind;
use ronin_core::report::EscalationTrigger;
use ronin_core::run::Run;
use ronin_core::task::{Task, TaskStatus};
use ronin_core::traits::memory::Memory;
use ronin_core::traits::mode::AgentMode;
use ronin_core::traits::scm::{ChecksState, PrState};
use ronin_core::traits::store::{ArtifactFilter, ArtifactStore, DraftFilter, DraftStore, RunStore};
use ronin_modes::{StatusReporterMode, mode_for};

const LEAKED: &str = "ghp_abcdefghijklmnopqrstuvwxyz0123456789";

/// The tracker now says "In Review"; Ronin's stored copy still says "To Do".
fn live_task() -> Task {
    let mut task = sample_task("PROJ-42", "Add login rate limit");
    task.status = TaskStatus::InReview;
    task.raw_status = "In Review".into();
    task.assignee = Some("Alice Example".into());
    task
}

async fn kit_with_state(llm_script: &[&str]) -> (MockKit, Task) {
    let mut kit = MockKit::new();
    kit.llm = Arc::new(MockLlm::with_script(llm_script.iter().copied()));
    let live = live_task();
    kit.tracker.add(live.clone());

    let repo = live.repo.clone().unwrap();
    let mut pr = MockScm::pull_request(
        &repo,
        17,
        "ronin/feat/proj-42-add-login-rate-limit",
        "feat(auth): PROJ-42 rate limit logins",
        PrState::Draft,
    );
    pr.checks = ChecksState::Failing;
    kit.scm.add_pull_request(pr);
    kit.scm.add_pull_request(MockScm::pull_request(
        &repo,
        3,
        "chore/deps",
        "chore: bump deps",
        PrState::Open,
    ));

    let mut why = MemoryRecord::new(
        MemoryKind::RunSummary,
        format!("PROJ-42 limits are per IP because the gateway hides user ids. Debug token {LEAKED} was used."),
    );
    why.metadata.task_key = Some("PROJ-42".into());
    kit.memory.remember(vec![why]).await.unwrap();

    let mut stale = live.clone();
    stale.status = TaskStatus::Todo;
    stale.raw_status = "To Do".into();
    (kit, stale)
}

async fn context(kit: &MockKit, snapshot: Task, run: Run) -> RunContext {
    kit.store.insert_run(&run).await.unwrap();
    RunContext::open(run, snapshot, Arc::new(kit.services())).await.unwrap()
}

const GOOD_ANSWER: &str = r#"{
  "answer": "PROJ-42 is in review, but draft PR #17 has failing checks [E1][E2]",
  "supporting": ["Limits are per IP because the gateway hides user ids [E3]", "Ships Friday for sure"],
  "risks": ["Per-IP limits can lock out users behind a shared NAT"],
  "next": "Fix the failing checks on PR #17, then mark it ready",
  "reconciliation": "Tracker and PR are live and agree; memory only explains the design"
}"#;

#[tokio::test]
async fn answers_from_live_state_and_drafts_without_sending() {
    let (kit, snapshot) = kit_with_state(&[GOOD_ANSWER]).await;
    let run = Run::new(&snapshot, ModeKind::StatusReporter, Budget::default())
        .with_ask("Is PROJ-42 going to make Friday?")
        .with_reply_to(DraftTarget::new(ChannelKind::Slack, "#eng-status"));
    let mut ctx = context(&kit, snapshot, run).await;

    let mode = StatusReporterMode::new();
    mode.preflight(&ctx).await.unwrap();
    let outcome = mode.execute(&mut ctx).await.unwrap();
    let card = &outcome.card;

    assert_eq!(card.ask, "Is PROJ-42 going to make Friday?");
    assert_eq!(
        card.done[0],
        "PROJ-42 is in review, but draft PR #17 has failing checks [E1][E2]"
    );
    assert_eq!(
        card.done[1],
        "Limits are per IP because the gateway hides user ids [E3]"
    );
    assert!(
        card.done.iter().all(|d| !d.contains("Friday for sure")),
        "uncited claim dropped"
    );
    assert!(
        card.done
            .last()
            .unwrap()
            .starts_with("Reconciled: Tracker and PR are live")
    );
    assert!(
        card.proof[0].starts_with("[E1] PROJ-42 \"Add login rate limit\" is In Review (in_review)"),
        "live state, not the stale snapshot"
    );
    assert!(card.proof[1].starts_with("[E2] PR #17"));
    assert!(card.proof[2].starts_with("[E3] run_summary memory"));
    assert_eq!(card.proof.last().unwrap(), &format!("run {}", ctx.run().id));
    assert!(card.risks.contains(&"PR #17 has failing checks [E2]".to_string()));
    assert!(
        card.risks
            .contains(&"Dropped 1 uncited statement(s) from the model's draft".to_string())
    );
    assert!(
        card.proof.iter().all(|p| !p.contains("#3")),
        "unrelated PRs are not evidence"
    );
    assert_eq!(card.next, "Fix the failing checks on PR #17, then mark it ready");
    assert!(
        outcome
            .lessons
            .starts_with("PROJ-42 is in review, but draft PR #17 has failing checks."),
        "{}",
        outcome.lessons
    );
    assert!(!outcome.lessons.contains("[E"));

    // The secret in memory never reaches the model.
    let requests = kit.llm.requests();
    assert_eq!(requests.len(), 1);
    let prompt = &requests[0].messages[1].content;
    assert!(
        prompt.contains("gateway hides user ids") && !prompt.contains(LEAKED),
        "{prompt}"
    );
    let artifacts = kit.store.list_artifacts(&ArtifactFilter::default()).await.unwrap();
    let everything = format!("{card}\n{}\n{artifacts:?}", outcome.lessons);
    assert!(
        !everything.contains(LEAKED),
        "card, lessons and artifacts are redacted too"
    );

    // Drafted, held for a human, nothing sent.
    let drafts = kit.store.list_drafts(&DraftFilter::default()).await.unwrap();
    assert_eq!(drafts.len(), 1);
    assert_eq!(
        (drafts[0].status, drafts[0].target.address.as_str()),
        (DraftStatus::Pending, "#eng-status")
    );
    assert_eq!(drafts[0].body, card.to_string());
    assert!(kit.slack.sent().is_empty());

    let artifacts = kit
        .store
        .list_artifacts(&ArtifactFilter {
            run_id: Some(ctx.run().id),
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(
        artifacts.iter().map(|a| a.kind).collect::<Vec<_>>(),
        [ArtifactKind::RunLog, ArtifactKind::Other]
    );
    assert_eq!(
        ctx.terminator(outcome.status).to_string(),
        format!(
            "RONIN_DONE · run_id={} · mode=status_reporter · status=success · artifacts=2 · drafts=1",
            ctx.run().id
        )
    );
}

#[tokio::test]
async fn a_resumed_run_replays_the_answer_and_the_draft() {
    let (kit, snapshot) = kit_with_state(&[GOOD_ANSWER]).await;
    let run = Run::new(&snapshot, ModeKind::StatusReporter, Budget::default())
        .with_reply_to(DraftTarget::new(ChannelKind::Slack, "#eng-status"));
    let mut first = context(&kit, snapshot.clone(), run.clone()).await;
    let a = StatusReporterMode.execute(&mut first).await.unwrap();

    let mut resumed = RunContext::open(first.run().clone(), snapshot, Arc::new(kit.services()))
        .await
        .unwrap();
    let b = StatusReporterMode.execute(&mut resumed).await.unwrap();

    assert_eq!(a.card, b.card);
    assert_eq!(kit.llm.requests().len(), 1, "the model is paid once");
    assert_eq!(
        kit.store.list_drafts(&DraftFilter::default()).await.unwrap().len(),
        1,
        "one draft, not two"
    );
    assert_eq!(a.card.ask, "What is the status of PROJ-42?");
}

#[tokio::test]
async fn degrades_to_evidence_when_sources_and_model_fail() {
    let (kit, mut snapshot) = kit_with_state(&["sure thing, all good!"]).await;
    // A ticket the tracker no longer returns, in a repo with no PRs mentioning it.
    snapshot.external.key = "PROJ-99".into();
    snapshot.status = TaskStatus::InProgress;
    snapshot.raw_status = "In Progress".into();
    let run = Run::new(&snapshot, ModeKind::StatusReporter, Budget::default());
    let mut ctx = context(&kit, snapshot, run).await;

    let outcome = StatusReporterMode.execute(&mut ctx).await.unwrap();
    let card = &outcome.card;
    assert_eq!(card.done[0], "PROJ-99 is In Progress in the tracker [E1]");
    assert!(card.done.last().unwrap().contains("Tracker unreachable"), "{card}");
    assert!(card.proof[0].starts_with("[E1] PROJ-99"));
    let risks = card.risks.join("\n");
    assert!(
        risks.contains("PROJ-99 is In Progress but no pull request mentions it [E1]"),
        "{risks}"
    );
    assert!(risks.contains("Could not check: tracker:"), "{risks}");
    assert!(risks.contains("The model's reply was unreadable"), "{risks}");
    assert_eq!(card.next, "Ask Alice Example for an update");
    assert!(
        kit.store.list_drafts(&DraftFilter::default()).await.unwrap().is_empty(),
        "no reply target, no draft"
    );
}

#[tokio::test]
async fn comment_targets_are_out_of_contract() {
    let (kit, snapshot) = kit_with_state(&[]).await;
    let run = Run::new(&snapshot, ModeKind::StatusReporter, Budget::default())
        .with_reply_to(DraftTarget::new(ChannelKind::JiraComment, "PROJ-42"));
    let ctx = context(&kit, snapshot, run).await;
    let Err(RoninError::Escalation(e)) = StatusReporterMode.preflight(&ctx).await else {
        panic!("expected an escalation");
    };
    assert!(matches!(e.trigger, Some(EscalationTrigger::OutOfContract { .. })));
    assert!(
        e.to_string()
            .starts_with("BLOCKED · StatusReporter cannot draft to `jira_comment`")
    );
    assert!(kit.llm.requests().is_empty(), "nothing spent");
}

#[test]
fn registry_builds_every_mode() {
    for kind in ModeKind::ALL {
        assert_eq!(mode_for(*kind).unwrap().kind(), *kind);
    }
}
