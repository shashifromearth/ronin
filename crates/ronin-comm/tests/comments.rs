//! GitHub and Jira comment channels through the real send gate: a Review/Triage draft is held,
//! a human approves it, and only then is it posted, byte for byte as approved.

use std::sync::Arc;

use ronin_comm::{GitHubComments, GitHubCommentsConfig, JiraComments, JiraCommentsConfig};
use ronin_core::audit::Actor;
use ronin_core::budget::Budget;
use ronin_core::context::{RunContext, Services};
use ronin_core::draft::{ChannelKind, DraftStatus};
use ronin_core::mock::{MockKit, sample_task};
use ronin_core::mode::ModeKind;
use ronin_core::policy::Approval;
use ronin_core::run::Run;
use ronin_core::secret::Secret;
use ronin_core::traits::comm::OutboundMessage;
use ronin_core::traits::store::RunStore;
use ronin_http::HttpConfig;
use serde_json::json;
use wiremock::matchers::{body_partial_json, header, method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

const GH_TOKEN: &str = "ghp_commenttoken0123456789abcdefghijkl";
const JIRA_TOKEN: &str = "jira-api-token-0123456789";

fn http() -> HttpConfig {
    HttpConfig {
        max_retries: 0,
        ..HttpConfig::default()
    }
}

async fn context(services: Arc<Services>, kit: &MockKit, mode: ModeKind) -> RunContext {
    let task = sample_task("PROJ-42", "Add login rate limit");
    let run = Run::new(&task, mode, Budget::default());
    kit.store.insert_run(&run).await.unwrap();
    RunContext::open(run, task, services).await.unwrap()
}

#[tokio::test]
async fn review_comments_are_held_then_posted_to_the_pull_request() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/repos/acme/api/issues/17/comments"))
        .and(header("authorization", format!("Bearer {GH_TOKEN}").as_str()))
        .and(body_partial_json(
            json!({ "body": "### Review of #17\n\n- [major] `src/lib.rs:3` limit is off by one" }),
        ))
        .respond_with(ResponseTemplate::new(201).set_body_json(json!({
            "id": 991, "html_url": "https://github.com/acme/api/pull/17#issuecomment-991"
        })))
        .expect(1)
        .mount(&server)
        .await;
    let channel = GitHubComments::new(
        GitHubCommentsConfig {
            api_url: server.uri(),
            http: http(),
        },
        Secret::new(GH_TOKEN),
    )
    .unwrap();
    let kit = MockKit::new();
    let services = Arc::new(kit.services().with_channel(Arc::new(channel)));
    let mut ctx = context(services.clone(), &kit, ModeKind::Review).await;

    let bad = ctx
        .draft(ChannelKind::PrComment, OutboundMessage::new("acme/api", "x"))
        .await;
    assert!(bad.is_err(), "an address without a number is refused at compose time");

    let draft = ctx
        .draft(
            ChannelKind::PrComment,
            OutboundMessage::new("acme/api#17", "- [major] `src/lib.rs:3` limit is off by one")
                .with_subject("Review of #17"),
        )
        .await
        .unwrap();
    assert_eq!(draft.status, DraftStatus::Pending, "draft_only holds it");
    assert!(server.received_requests().await.unwrap().is_empty());

    services
        .approve_draft(draft.id, Approval::human("alice", None))
        .await
        .unwrap();
    let sent = services
        .send_draft(draft.id, Actor::Human { id: "alice".into() })
        .await
        .unwrap();
    assert_eq!(sent.status, DraftStatus::Sent);
}

#[tokio::test]
async fn triage_comments_go_to_jira_cloud_as_adf_and_to_data_center_as_text() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/rest/api/3/issue/PROJ-42/comment"))
        .and(body_partial_json(json!({ "body": { "type": "doc", "version": 1 } })))
        .respond_with(ResponseTemplate::new(201).set_body_json(json!({ "id": "10001" })))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/dc/rest/api/2/issue/PROJ-42/comment"))
        .and(header("authorization", format!("Bearer {JIRA_TOKEN}").as_str()))
        .and(body_partial_json(json!({ "body": "Triage\n\n- kind: bug" })))
        .respond_with(ResponseTemplate::new(201).set_body_json(json!({ "id": "77" })))
        .expect(1)
        .mount(&server)
        .await;

    for (cloud, base) in [(true, server.uri()), (false, format!("{}/dc", server.uri()))] {
        let channel = JiraComments::new(
            JiraCommentsConfig {
                base_url: base,
                cloud,
                email: cloud.then(|| "bot@example.com".to_string()),
                http: http(),
            },
            Secret::new(JIRA_TOKEN),
        )
        .unwrap();
        let kit = MockKit::new();
        let services = Arc::new(kit.services().with_channel(Arc::new(channel)));
        let mut ctx = context(services.clone(), &kit, ModeKind::Triage).await;
        let draft = ctx
            .draft(
                ChannelKind::JiraComment,
                OutboundMessage::new("proj-42", "- kind: bug").with_subject("Triage"),
            )
            .await
            .unwrap();
        assert_eq!(draft.target.address, "PROJ-42");
        assert_eq!(draft.status, DraftStatus::Pending);
        services
            .approve_draft(draft.id, Approval::human("alice", None))
            .await
            .unwrap();
        let sent = services
            .send_draft(draft.id, Actor::Human { id: "alice".into() })
            .await
            .unwrap();
        assert_eq!(sent.status, DraftStatus::Sent, "cloud={cloud}");
    }

    assert!(
        JiraComments::new(
            JiraCommentsConfig {
                base_url: server.uri(),
                ..Default::default()
            },
            Secret::new(JIRA_TOKEN)
        )
        .is_err(),
        "cloud needs the account email"
    );
}
