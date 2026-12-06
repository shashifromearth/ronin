//! Triggers over the in-memory store: who may ask, once only, limits, dry checks, and `serve`.

use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use ronin_core::audit::AuditAction;
use ronin_core::context::RunContext;
use ronin_core::mock::{MockKit, sample_task};
use ronin_core::mode::ModeKind;
use ronin_core::repo::{RepoRef, ScmKind};
use ronin_core::report::StatusCard;
use ronin_core::run::RunState;
use ronin_core::task::TrackerKind;
use ronin_core::traits::mode::{AgentMode, ModeOutcome};
use ronin_core::traits::store::{AuditLog, RunFilter, RunStore};
use ronin_core::traits::trigger::{TriggerEvent, TriggerKind, TriggerSource};
use ronin_core::{Result, RoninError};
use ronin_scheduler::{
    ModeResolver, Scheduler, SchedulerConfig, TriggerConfig, TriggerDecision, TriggerReport, Triggers,
};

/// A code host with scripted events. `alice` owns the token.
struct FakeHost {
    events: Mutex<Vec<TriggerEvent>>,
    polls: AtomicU32,
    whoami_fails: AtomicBool,
    since: Mutex<Vec<DateTime<Utc>>>,
}

impl FakeHost {
    fn new(events: Vec<TriggerEvent>) -> Arc<Self> {
        Arc::new(Self {
            events: Mutex::new(events),
            polls: AtomicU32::new(0),
            whoami_fails: AtomicBool::new(false),
            since: Mutex::new(Vec::new()),
        })
    }

    fn push(&self, event: TriggerEvent) {
        self.events.lock().unwrap().push(event);
    }
}

#[async_trait]
impl TriggerSource for FakeHost {
    fn name(&self) -> &str {
        "github"
    }

    /// The mock kit's tracker.
    fn tracker(&self) -> TrackerKind {
        TrackerKind::Jira
    }

    async fn poll(&self, since: DateTime<Utc>) -> Result<Vec<TriggerEvent>> {
        self.polls.fetch_add(1, Ordering::SeqCst);
        self.since.lock().unwrap().push(since);
        Ok(self
            .events
            .lock()
            .unwrap()
            .iter()
            .filter(|e| e.at >= since)
            .cloned()
            .collect())
    }

    async fn whoami(&self) -> Result<String> {
        if self.whoami_fails.load(Ordering::SeqCst) {
            return Err(RoninError::Provider {
                provider: "github".into(),
                message: "502 Bad Gateway".into(),
                status: Some(502),
                retryable: true,
            });
        }
        Ok("alice".into())
    }
}

fn event(id: &str, kind: TriggerKind, number: u64, actor: &str, text: &str) -> TriggerEvent {
    TriggerEvent {
        id: format!("github:acme/api/{id}"),
        kind,
        repo: RepoRef::new(ScmKind::GitHub, "acme", "api"),
        number,
        is_pull_request: false,
        actor: actor.into(),
        actor_has_access: false,
        text: text.into(),
        url: format!("https://github.com/acme/api/issues/{number}"),
        at: Utc::now(),
    }
}

fn pr(mut e: TriggerEvent) -> TriggerEvent {
    e.is_pull_request = true;
    e.url = e.url.replace("/issues/", "/pull/");
    e
}

/// Completes at once.
struct Quick(ModeKind);

#[async_trait]
impl AgentMode for Quick {
    fn kind(&self) -> ModeKind {
        self.0
    }

    async fn execute(&self, _ctx: &mut RunContext) -> Result<ModeOutcome> {
        Ok(ModeOutcome::success(
            StatusCard {
                ask: "test".into(),
                done: vec!["done".into()],
                proof: vec!["test".into()],
                risks: Vec::new(),
                next: "nothing".into(),
            },
            "",
        ))
    }
}

fn kit() -> MockKit {
    let kit = MockKit::new();
    for n in [17, 18, 19, 30, 31] {
        kit.tracker
            .add(sample_task(&format!("acme/api#{n}"), &format!("Issue {n}")));
    }
    kit
}

fn scheduler(kit: &MockKit) -> Scheduler {
    let resolver: ModeResolver = Arc::new(|kind| Some(Arc::new(Quick(kind)) as Arc<dyn AgentMode>));
    let services = kit.services();
    let config = SchedulerConfig {
        poll_interval_ms: 20,
        retry_backoff_secs: 0,
        pr_sync_secs: 0,
        ..SchedulerConfig::default()
    };
    Scheduler::new(Arc::new(services), resolver, config)
}

fn decisions(reports: &[TriggerReport]) -> Vec<(u64, String)> {
    reports
        .iter()
        .flat_map(|r| &r.outcomes)
        .map(|o| {
            let d = match &o.decision {
                TriggerDecision::Queued { mode, .. } => format!("queued {mode}"),
                TriggerDecision::WouldQueue { mode } => format!("would queue {mode}"),
                TriggerDecision::Refused { reason } => format!("refused: {reason}"),
            };
            (o.event.number, d)
        })
        .collect()
}

async fn audit(kit: &MockKit, action: AuditAction) -> Vec<ronin_core::audit::AuditEntry> {
    kit.store
        .list_audit(0, 10_000)
        .await
        .unwrap()
        .into_iter()
        .map(|s| s.entry)
        .filter(|e| e.action == action)
        .collect()
}

#[tokio::test]
async fn allowed_people_queue_runs_once_and_strangers_are_refused() {
    let kit = kit();
    let host = FakeHost::new(vec![
        event(
            "comment/1",
            TriggerKind::Comment,
            17,
            "Alice",
            "/ronin fix\nkeep the public API",
        ),
        event("comment/2", TriggerKind::Comment, 18, "mallory", "/ronin fix"),
        event("event/3", TriggerKind::Label, 19, "alice", "ronin:triage"),
        event("comment/4", TriggerKind::Comment, 17, "alice", "thanks, looks good"),
        pr(event("comment/5", TriggerKind::Comment, 20, "alice", "/ronin fix")),
        pr(event(
            "comment/6",
            TriggerKind::Comment,
            21,
            "alice",
            "/ronin review focus on errors",
        )),
        event("comment/7", TriggerKind::Comment, 99, "alice", "/ronin fix"),
        event("comment/8", TriggerKind::Comment, 30, "alice", "/ronin deploy"),
    ]);
    let s = scheduler(&kit);
    let triggers = Triggers::new(vec![host.clone()], TriggerConfig::default());

    let reports = triggers.poll(&s, true).await.unwrap();
    assert!(reports[0].failed.is_empty(), "{:?}", reports[0].failed);
    assert_eq!(reports[0].polled, 8);
    let got = decisions(&reports);
    assert_eq!(got.len(), 7, "the thank-you is not addressed to Ronin: {got:?}");
    assert_eq!(got[0], (17, "queued development".into()));
    assert!(got[1].1.contains("@mallory may not start Ronin runs"), "{got:?}");
    assert_eq!(got[2], (19, "queued triage".into()));
    assert!(
        got[3].1.contains("only review runs start from a pull request"),
        "{got:?}"
    );
    assert_eq!(got[4], (21, "queued review".into()));
    assert!(
        got[5].1.contains("acme/api#99 is not an issue Ronin can read"),
        "{got:?}"
    );
    assert!(got[6].1.contains("unknown command `deploy`"), "{got:?}");

    let runs = kit.store.list_runs(&RunFilter::default()).await.unwrap();
    assert_eq!(runs.len(), 3);
    let dev = runs.iter().find(|r| r.mode == ModeKind::Development).unwrap();
    assert_eq!(dev.task_key, "acme/api#17");
    assert_eq!(dev.ask.as_deref(), Some("keep the public API"));
    assert!(
        runs.iter().all(|r| r.reply_to.is_none()),
        "no extra reply: Triage and Review draft on the thread themselves"
    );
    let review = runs.iter().find(|r| r.mode == ModeKind::Review).unwrap();
    assert_eq!(review.task_key, "acme/api#21");
    assert_eq!(review.ask.as_deref(), Some("review #21\nfocus on errors"));

    let queued = audit(&kit, AuditAction::RunQueued).await;
    assert!(
        queued
            .iter()
            .all(|e| e.details["requested_by"] == "github:Alice" || e.details["requested_by"] == "github:alice"),
        "{queued:?}"
    );
    let received = audit(&kit, AuditAction::TriggerReceived).await;
    assert_eq!(received.len(), 3);
    assert!(received.iter().all(|e| e.run_id.is_some() && e.task_id.is_some()));
    assert_eq!(audit(&kit, AuditAction::TriggerRefused).await.len(), 4);

    // Again, and after a restart: nothing is acted on twice.
    assert!(decisions(&triggers.poll(&s, true).await.unwrap()).is_empty());
    let restarted = Triggers::new(vec![host.clone()], TriggerConfig::default());
    assert!(decisions(&restarted.poll(&s, true).await.unwrap()).is_empty());
    assert_eq!(kit.store.list_runs(&RunFilter::default()).await.unwrap().len(), 3);

    // The second poll looked back from the first, with an overlap, not from the start.
    let since = host.since.lock().unwrap().clone();
    assert!(since[1] > since[0]);
}

#[tokio::test]
async fn check_changes_nothing() {
    let kit = kit();
    let host = FakeHost::new(vec![event(
        "comment/1",
        TriggerKind::Comment,
        17,
        "alice",
        "/ronin fix",
    )]);
    let s = scheduler(&kit);
    let triggers = Triggers::new(vec![host], TriggerConfig::default());
    assert_eq!(
        decisions(&triggers.poll(&s, false).await.unwrap()),
        vec![(17, "would queue development".into())]
    );
    assert!(kit.store.list_runs(&RunFilter::default()).await.unwrap().is_empty());
    assert!(audit(&kit, AuditAction::TriggerRefused).await.is_empty());
    assert_eq!(
        decisions(&triggers.poll(&s, true).await.unwrap()),
        vec![(17, "queued development".into())]
    );
}

#[tokio::test]
async fn limits_hold_the_line() {
    let kit = kit();
    let host = FakeHost::new(vec![
        event("comment/1", TriggerKind::Comment, 17, "alice", "/ronin fix"),
        event("event/2", TriggerKind::Label, 17, "alice", "ronin:fix"),
        event("comment/3", TriggerKind::Comment, 18, "alice", "/ronin fix"),
    ]);
    let s = scheduler(&kit);
    let config = TriggerConfig {
        max_runs_per_hour: 2,
        max_cost: Some(ronin_core::budget::Usd::from_dollars(0.5)),
        ..TriggerConfig::default()
    };
    let triggers = Triggers::new(vec![host.clone()], config.clone());
    let got = decisions(&triggers.poll(&s, true).await.unwrap());
    assert_eq!(got[0], (17, "queued development".into()));
    assert!(got[1].1.contains("already queued or running"), "{got:?}");
    assert_eq!(got[2], (18, "queued development".into()));
    let runs = kit.store.list_runs(&RunFilter::default()).await.unwrap();
    assert!(
        runs.iter()
            .all(|r| r.budget.max_cost == Some(ronin_core::budget::Usd::from_dollars(0.5))),
        "the trigger cap lowers [budget]"
    );

    // The hourly limit counts runs queued by earlier processes too.
    host.push(event("comment/4", TriggerKind::Comment, 19, "alice", "/ronin triage"));
    let restarted = Triggers::new(vec![host], config);
    let got = decisions(&restarted.poll(&s, true).await.unwrap());
    assert!(got[0].1.contains("limit of 2 triggered runs an hour"), "{got:?}");
}

#[tokio::test]
async fn a_failed_lookup_of_me_retries_next_poll() {
    let kit = kit();
    let host = FakeHost::new(vec![event(
        "comment/1",
        TriggerKind::Comment,
        17,
        "alice",
        "/ronin fix",
    )]);
    host.whoami_fails.store(true, Ordering::SeqCst);
    let s = scheduler(&kit);
    let triggers = Triggers::new(vec![host.clone()], TriggerConfig::default());
    let reports = triggers.poll(&s, true).await.unwrap();
    assert!(reports[0].failed[0].contains("502"), "{:?}", reports[0].failed);
    assert!(reports[0].outcomes.is_empty());
    assert_eq!(
        host.polls.load(Ordering::SeqCst),
        0,
        "no poll without knowing who `me` is"
    );
    host.whoami_fails.store(false, Ordering::SeqCst);
    assert_eq!(
        decisions(&triggers.poll(&s, true).await.unwrap()),
        vec![(17, "queued development".into())]
    );
}

#[tokio::test]
async fn serve_polls_and_runs_what_was_triggered() {
    let kit = kit();
    let host = FakeHost::new(vec![event(
        "comment/1",
        TriggerKind::Comment,
        31,
        "alice",
        "/ronin fix",
    )]);
    let triggers = Triggers::new(
        vec![host.clone()],
        TriggerConfig {
            poll_secs: 1,
            ..TriggerConfig::default()
        },
    );
    let s = Arc::new(scheduler(&kit).with_triggers(triggers));
    let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
    let serving = tokio::spawn(Arc::clone(&s).serve(async {
        let _ = stopped.await;
    }));
    let mut done = None;
    for _ in 0..300 {
        let runs = kit.store.list_runs(&RunFilter::default()).await.unwrap();
        if let Some(run) = runs.into_iter().find(|r| r.state == RunState::Completed) {
            done = Some(run);
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let _ = stop.send(());
    serving.await.unwrap().unwrap();
    let run = done.expect("the triggered run completed under serve");
    assert_eq!(run.task_key, "acme/api#31");
    assert!(host.polls.load(Ordering::SeqCst) >= 1);
}

#[tokio::test]
async fn an_absurd_lookback_is_cut_to_a_week() {
    let kit = kit();
    let host = FakeHost::new(Vec::new());
    let s = scheduler(&kit);
    let config = TriggerConfig {
        lookback_mins: u64::MAX,
        ..TriggerConfig::default()
    };
    Triggers::new(vec![host.clone()], config).poll(&s, true).await.unwrap();
    let since = host.since.lock().unwrap()[0];
    let week = chrono::Duration::days(7);
    assert!(Utc::now() - since <= week + chrono::Duration::minutes(1), "{since}");
}
