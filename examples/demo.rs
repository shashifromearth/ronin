//! Ronin's safety loop end to end, offline, in about a second:
//!
//! 1. A task arrives from the (mock) tracker; a draft PR for it already exists with failing CI.
//! 2. A StatusReporter run is queued and executed by the real scheduler and send gate.
//! 3. The status card is drafted to Slack and **held**: the policy is `draft_only`.
//! 4. Sending without approval is refused, and the refusal is audited.
//! 5. A human approves the exact text; only then does it go out.
//! 6. The audit chain is verified.
//!
//! Run it with `cargo run -p ronin-examples --example demo`. The providers are the in-memory
//! mocks from `ronin_core::mock`; the scheduler, `RunContext`, send gate, redactor and audit log
//! are the production code.

use std::sync::Arc;

use ronin_core::audit::Actor;
use ronin_core::draft::{ChannelKind, DraftStatus, DraftTarget};
use ronin_core::mock::{MockKit, MockLlm, MockScm, sample_task};
use ronin_core::mode::ModeKind;
use ronin_core::policy::Approval;
use ronin_core::task::TaskStatus;
use ronin_core::traits::scm::{ChecksState, PrState};
use ronin_core::traits::store::DraftFilter;
use ronin_scheduler::{RunRequest, Scheduler, SchedulerConfig};

/// What the (mock) model answers. Claims must cite evidence ids; uncited ones are dropped.
const MODEL_ANSWER: &str = r#"{
  "answer": "PROJ-42 is in review, but draft PR #17 has failing checks [E1][E2]",
  "supporting": ["Ships Friday for sure"],
  "risks": ["Per-IP limits can lock out users behind a shared NAT"],
  "next": "Fix the failing checks on PR #17, then mark it ready",
  "reconciliation": "Tracker and PR agree"
}"#;

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    // 1. The world: a task in review, its draft PR with red CI.
    let mut kit = MockKit::new();
    kit.llm = Arc::new(MockLlm::with_script([MODEL_ANSWER]));
    let mut task = sample_task("PROJ-42", "Add login rate limit");
    task.status = TaskStatus::InReview;
    task.raw_status = "In Review".into();
    kit.tracker.add(task.clone());
    let repo = task.repo.clone().expect("sample task has a repo");
    let mut pr = MockScm::pull_request(
        &repo,
        17,
        "ronin/feat/proj-42",
        "feat(auth): PROJ-42 rate limit logins",
        PrState::Draft,
    );
    pr.checks = ChecksState::Failing;
    kit.scm.add_pull_request(pr);

    let services = Arc::new(kit.services());
    let scheduler = Scheduler::new(
        services.clone(),
        Arc::new(ronin_modes::mode_for),
        SchedulerConfig::default(),
    );

    // 2. Queue and run.
    let mut request = RunRequest::new(ModeKind::StatusReporter);
    request.ask = Some("Will PROJ-42 make Friday?".into());
    request.reply_to = Some(DraftTarget::new(ChannelKind::Slack, "#eng-status"));
    let run = scheduler.enqueue(&task, request).await?;
    println!("queued   {} ({} for {})", run.id, run.mode, run.task_key);
    let report = scheduler.run_now(run.id).await?;
    println!("finished {} → {}\n", report.run.id, report.run.state);
    println!("{}\n", report.run.summary.as_deref().unwrap_or("(no summary)"));

    // 3. The card was drafted, not sent.
    let drafts = services.store.list_drafts(&DraftFilter::default()).await?;
    let draft = drafts.first().ok_or("expected a draft")?;
    println!(
        "draft    {} to {}:{} is {}",
        draft.id, draft.target.channel, draft.target.address, draft.status
    );
    assert_eq!(draft.status, DraftStatus::Pending);
    assert!(kit.slack.sent().is_empty());

    // 4. Sending without approval is refused.
    let alice = Actor::Human { id: "alice".into() };
    let refused = services
        .send_draft(draft.id, alice.clone())
        .await
        .expect_err("the gate holds");
    println!("send     refused: {refused}");

    // 5. A human approves, then sends.
    services
        .approve_draft(draft.id, Approval::human("alice", Some("checked the card".into())))
        .await?;
    let sent = services.send_draft(draft.id, alice).await?;
    println!(
        "send     {} after alice approved (messages delivered: {})",
        sent.status,
        kit.slack.sent().len()
    );

    // 6. Every step above is in a hash-chained audit log.
    let entries = services.store.verify_audit().await?;
    println!("\naudit    chain intact, {entries} entries:");
    for e in services.store.list_audit(0, 100).await? {
        println!("  {:>3} {:<18} {}", e.seq, e.entry.action.to_string(), e.entry.subject);
    }
    Ok(())
}
