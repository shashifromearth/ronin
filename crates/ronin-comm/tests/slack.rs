//! SlackComm through the real send gate: `RunContext::draft` → hold or auto-release →
//! `Services::approve_draft` / `send_draft` → mock Slack.

use std::sync::Arc;

use ronin_comm::{SlackComm, SlackConfig};
use ronin_core::audit::Actor;
use ronin_core::audit::AuditAction;
use ronin_core::budget::Budget;
use ronin_core::context::{RunContext, Services};
use ronin_core::draft::{ChannelKind, DraftStatus};
use ronin_core::mock::{MockKit, sample_task};
use ronin_core::mode::ModeKind;
use ronin_core::policy::{Approval, SendPolicy, SendPolicyConfig};
use ronin_core::run::Run;
use ronin_core::secret::Secret;
use ronin_core::traits::comm::OutboundMessage;
use ronin_core::traits::store::{AuditLog, DraftStore, RunStore};
use ronin_http::HttpConfig;
use serde_json::json;
use wiremock::matchers::{body_partial_json, header, method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

const TOKEN: &str = "xoxb-1111-2222-abcdefghijklmnop";

fn slack(server: &MockServer) -> SlackComm {
    let config = SlackConfig {
        api_url: format!("{}/api", server.uri()),
        http: HttpConfig {
            max_retries: 0,
            ..HttpConfig::default()
        },
        ..SlackConfig::default()
    };
    SlackComm::new(config, Secret::new(TOKEN)).unwrap()
}

async fn context(server: &MockServer, policy: SendPolicyConfig) -> (MockKit, Arc<Services>, RunContext) {
    let kit = MockKit::new();
    let services = Arc::new(
        kit.services()
            .with_channel(Arc::new(slack(server)))
            .with_send_policy(policy),
    );
    let task = sample_task("PROJ-42", "Add login rate limit");
    let run = Run::new(&task, ModeKind::StatusReporter, Budget::default());
    kit.store.insert_run(&run).await.unwrap();
    let ctx = RunContext::open(run, task, services.clone()).await.unwrap();
    (kit, services, ctx)
}

async fn posts(server: &MockServer) -> usize {
    server
        .received_requests()
        .await
        .unwrap()
        .iter()
        .filter(|r| r.url.path().ends_with("chat.postMessage"))
        .count()
}

async fn slack_ok(server: &MockServer) {
    Mock::given(method("POST"))
        .and(path("/api/chat.postMessage"))
        .and(header("authorization", format!("Bearer {TOKEN}").as_str()))
        .and(body_partial_json(json!({
            "channel": "#eng",
            "text": "*PROJ-42 status*\n*Done*\n• Opened <https://github.com/acme/api/pull/17|draft PR #17>",
            "unfurl_links": false
        })))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(json!({ "ok": true, "channel": "C0ENG", "ts": "1712345678.000100" })),
        )
        .mount(server)
        .await;
    Mock::given(method("POST"))
        .and(path("/api/chat.getPermalink"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "ok": true, "permalink": "https://acme.slack.com/archives/C0ENG/p1712345678000100"
        })))
        .mount(server)
        .await;
}

fn card() -> OutboundMessage {
    OutboundMessage::new(
        "#eng",
        "## Done\n- Opened [draft PR #17](https://github.com/acme/api/pull/17)",
    )
    .with_subject("PROJ-42 status")
}

#[tokio::test]
async fn draft_only_holds_until_a_human_approves() {
    let server = MockServer::start().await;
    slack_ok(&server).await;
    let (kit, services, mut ctx) = context(&server, SendPolicyConfig::default()).await;

    let draft = ctx.draft(ChannelKind::Slack, card()).await.unwrap();
    assert_eq!(draft.status, DraftStatus::Pending);
    assert_eq!(posts(&server).await, 0, "draft_only: nothing leaves");

    // Sending without approval is refused and audited.
    let human = Actor::Human { id: "alice".into() };
    assert!(services.send_draft(draft.id, human.clone()).await.is_err());
    assert_eq!(posts(&server).await, 0);

    services
        .approve_draft(draft.id, Approval::human("alice", None))
        .await
        .unwrap();
    let sent = services.send_draft(draft.id, human).await.unwrap();
    assert_eq!(sent.status, DraftStatus::Sent);
    let receipt = sent.receipt.unwrap();
    assert_eq!(receipt.external_id, "C0ENG:1712345678.000100");
    assert_eq!(
        receipt.url.as_deref(),
        Some("https://acme.slack.com/archives/C0ENG/p1712345678000100")
    );
    assert_eq!(posts(&server).await, 1);

    let actions: Vec<AuditAction> = kit
        .store
        .list_audit(0, 100)
        .await
        .unwrap()
        .iter()
        .map(|e| e.entry.action)
        .collect();
    for action in [
        AuditAction::DraftCreated,
        AuditAction::DraftHeld,
        AuditAction::PolicyDenied,
        AuditAction::DraftApproved,
        AuditAction::DraftSent,
    ] {
        assert!(actions.contains(&action), "missing {action}: {actions:?}");
    }
    kit.store.verify_audit().await.unwrap();
}

#[tokio::test]
async fn edits_after_approval_need_a_new_approval() {
    let server = MockServer::start().await;
    slack_ok(&server).await;
    let (kit, services, mut ctx) = context(&server, SendPolicyConfig::default()).await;
    let draft = ctx.draft(ChannelKind::Slack, card()).await.unwrap();
    let mut approved = services
        .approve_draft(draft.id, Approval::human("alice", None))
        .await
        .unwrap();

    // Tampering behind the approval's back: the stored body changes, the fingerprint does not.
    approved.body.push_str("\nAlso: deploy prod");
    kit.store.put_draft(&approved).await.unwrap();
    let err = services
        .send_draft(draft.id, Actor::Human { id: "alice".into() })
        .await
        .unwrap_err();
    assert!(err.to_string().contains("changed after it was approved"), "{err}");
    assert_eq!(posts(&server).await, 0);
}

#[tokio::test]
async fn slack_failures_mark_the_draft_failed_with_a_hint() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/api/chat.postMessage"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({ "ok": false, "error": "not_in_channel" })))
        .mount(&server)
        .await;
    let (kit, services, mut ctx) = context(&server, SendPolicyConfig::default()).await;
    let draft = ctx.draft(ChannelKind::Slack, card()).await.unwrap();
    services
        .approve_draft(draft.id, Approval::human("alice", None))
        .await
        .unwrap();
    let err = services
        .send_draft(draft.id, Actor::Human { id: "alice".into() })
        .await
        .unwrap_err()
        .to_string();
    assert!(
        err.contains("not_in_channel (invite the Ronin app to the channel)"),
        "{err}"
    );
    assert!(!err.contains(TOKEN));
    let stored = kit.store.get_draft(draft.id).await.unwrap();
    assert_eq!(stored.status, DraftStatus::Failed);
    assert!(stored.approval.is_none(), "a failed send needs a fresh approval");
}

#[tokio::test]
async fn allow_list_sends_only_to_listed_channels() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/api/chat.postMessage"))
        .and(body_partial_json(json!({ "channel": "#ronin-status" })))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(json!({ "ok": true, "channel": "C0RS", "ts": "1712345678.000200" })),
        )
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/api/chat.getPermalink"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({ "ok": false, "error": "missing_scope" })))
        .mount(&server)
        .await;
    let policy = SendPolicyConfig {
        mode: SendPolicy::AllowList,
        allow_list: vec!["slack:#ronin-*".parse().unwrap()],
    };
    let (_kit, _services, mut ctx) = context(&server, policy).await;

    let listed = ctx
        .draft(
            ChannelKind::Slack,
            OutboundMessage::new("#ronin-status", "PROJ-42 is green"),
        )
        .await
        .unwrap();
    assert_eq!(listed.status, DraftStatus::Sent);
    assert!(
        listed.receipt.unwrap().url.is_none(),
        "a missing permalink does not fail the send"
    );
    let held = ctx
        .draft(ChannelKind::Slack, OutboundMessage::new("#general", "PROJ-42 is green"))
        .await
        .unwrap();
    assert_eq!(held.status, DraftStatus::Pending);
    assert_eq!(posts(&server).await, 1);
}

#[tokio::test]
async fn bad_addresses_never_become_drafts() {
    let server = MockServer::start().await;
    let (kit, _services, mut ctx) = context(&server, SendPolicyConfig::default()).await;
    let err = ctx
        .draft(ChannelKind::Slack, OutboundMessage::new("general", "hi"))
        .await
        .unwrap_err();
    assert!(err.to_string().contains("expected a channel ID"), "{err}");
    assert!(kit.store.list_drafts(&Default::default()).await.unwrap().is_empty());
    assert!(
        SlackComm::new(
            SlackConfig::default(),
            Secret::new("https://hooks.slack.com/services/x")
        )
        .is_err()
    );
}
