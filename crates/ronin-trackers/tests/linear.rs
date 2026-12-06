//! `LinearTracker` against a mock Linear GraphQL endpoint (wiremock): filters, cursor paging,
//! the issue → `Task` mapping, identifiers, GraphQL errors, both auth schemes and redaction.

use ronin_core::RoninError;
use ronin_core::repo::ScmKind;
use ronin_core::secret::Secret;
use ronin_core::task::{Priority, TaskKind, TaskLinkKind, TaskQuery, TaskStatus};
use ronin_core::traits::tracker::IssueTracker;
use ronin_trackers::{HttpConfig, LinearAuth, LinearConfig, LinearTracker};
use serde_json::{Value, json};
use wiremock::matchers::{body_partial_json, header, method, path};
use wiremock::{Mock, MockServer, Request, ResponseTemplate};

const KEY: &str = "lin_api_secretsecretsecret0123456789";

fn fast_http() -> HttpConfig {
    HttpConfig {
        timeout_secs: 5,
        max_retries: 1,
        max_retry_wait_secs: 5,
        backoff_ms: 1,
    }
}

fn config(server: &MockServer) -> LinearConfig {
    let mut config = LinearConfig {
        api_url: format!("{}/graphql", server.uri()),
        team: Some("ENG".into()),
        page_size: 2,
        http: fast_http(),
        ..Default::default()
    };
    config
        .repos
        .components
        .insert("Billing".into(), "gitlab:acme/billing".into());
    config.repos.projects.insert("OPS".into(), "acme/ops".into());
    config
}

fn tracker(server: &MockServer) -> LinearTracker {
    LinearTracker::new(config(server), Secret::new(KEY)).unwrap()
}

fn issue(identifier: &str, state: &str, state_type: &str) -> Value {
    let team = identifier.split('-').next().unwrap();
    json!({
        "id": "9f0c3c1e-0000-4000-8000-000000000001",
        "identifier": identifier,
        "title": format!("Issue {identifier}"),
        "description": null,
        "priority": 0,
        "priorityLabel": "No priority",
        "url": format!("https://linear.app/acme/issue/{identifier}/x"),
        "branchName": format!("{}-x", identifier.to_lowercase()),
        "createdAt": "2026-11-01T09:00:00.000Z",
        "updatedAt": "2026-12-01T10:30:00.000Z",
        "state": { "name": state, "type": state_type },
        "team": { "key": team, "name": team },
        "project": null,
        "assignee": null,
        "creator": null,
        "labels": { "nodes": [] },
        "parent": null,
        "attachments": { "nodes": [] },
    })
}

fn rich_issue() -> Value {
    let mut i = issue("ENG-123", "In Review", "started");
    i["description"] = json!(
        "Login can be brute-forced.\n\n## Acceptance Criteria\n- [ ] Returns 429 after 5 tries\n- Logs the IP\n\n## Notes\nnone"
    );
    i["priority"] = json!(2.0);
    i["project"] = json!({ "name": "Billing" });
    i["assignee"] = json!({ "name": "alice", "displayName": "Alice Example", "email": "alice@example.com" });
    i["creator"] = json!({ "name": "bob", "displayName": "Bob Example", "email": "bob@example.com" });
    i["labels"] = json!({ "nodes": [{ "name": "Bug" }, { "name": "repo:github:acme/api" }] });
    i["parent"] =
        json!({ "identifier": "ENG-100", "title": "Harden auth", "url": "https://linear.app/acme/issue/ENG-100/y" });
    i["attachments"] = json!({ "nodes": [{ "title": "PR #17", "url": "https://github.com/acme/api/pull/17" }] });
    i
}

fn page(nodes: Vec<Value>, next: Option<&str>) -> ResponseTemplate {
    ResponseTemplate::new(200).set_body_json(json!({ "data": { "issues": {
        "nodes": nodes,
        "pageInfo": { "hasNextPage": next.is_some(), "endCursor": next },
    } } }))
}

async fn requests(server: &MockServer) -> Vec<Request> {
    server.received_requests().await.unwrap_or_default()
}

fn body(request: &Request) -> Value {
    serde_json::from_slice(&request.body).unwrap()
}

#[tokio::test]
async fn pull_filters_pages_and_maps() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/graphql"))
        .and(body_partial_json(json!({ "variables": { "after": "cursor-1" } })))
        .respond_with(page(vec![issue("OPS-7", "Todo", "unstarted")], None))
        .with_priority(1)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/graphql"))
        .and(header("authorization", KEY))
        .respond_with(page(
            vec![rich_issue(), issue("ENG-124", "In Progress", "started")],
            Some("cursor-1"),
        ))
        .mount(&server)
        .await;

    let query = TaskQuery {
        labels: vec!["bug".into()],
        statuses: vec![TaskStatus::InReview, TaskStatus::Todo],
        ..Default::default()
    };
    let tasks = tracker(&server).pull(&query).await.unwrap();
    assert_eq!(
        tasks.iter().map(|t| t.key()).collect::<Vec<_>>(),
        ["ENG-123", "OPS-7"],
        "ENG-124 is in progress"
    );

    let sent = requests(&server).await;
    assert_eq!(sent.len(), 2);
    let first = body(&sent[0]);
    assert!(
        first["query"]
            .as_str()
            .unwrap()
            .contains("issues(filter: $filter, first: $first, after: $after, orderBy: updatedAt)")
    );
    assert!(first["query"].as_str().unwrap().contains("identifier"));
    assert_eq!(
        first["variables"],
        json!({
            "filter": { "and": [
                { "team": { "key": { "eqIgnoreCase": "ENG" } } },
                { "labels": { "some": { "name": { "eqIgnoreCase": "bug" } } } },
                { "state": { "type": { "in": ["backlog", "started", "unstarted"] } } },
            ] },
            "first": 2,
            "after": null,
        })
    );
    assert_eq!(body(&sent[1])["variables"]["after"], "cursor-1");
    assert!(
        !sent[0]
            .headers
            .get("authorization")
            .unwrap()
            .to_str()
            .unwrap()
            .starts_with("Bearer")
    );

    let t = &tasks[0];
    assert_eq!(t.title, "Issue ENG-123");
    assert_eq!(
        (t.kind, t.status, t.raw_status.as_str()),
        (TaskKind::Bug, TaskStatus::InReview, "In Review")
    );
    assert_eq!(t.priority, Priority::High);
    assert_eq!(t.labels, ["Bug", "repo:github:acme/api"]);
    assert_eq!(t.assignee.as_deref(), Some("Alice Example"));
    assert_eq!(t.reporter.as_deref(), Some("Bob Example"));
    assert_eq!(t.acceptance_criteria, ["Returns 429 after 5 tries", "Logs the IP"]);
    assert_eq!(
        t.external.url.as_deref(),
        Some("https://linear.app/acme/issue/ENG-123/x")
    );
    let repo = t.repo.as_ref().unwrap();
    assert_eq!(
        (repo.provider, repo.slug().as_str()),
        (ScmKind::GitHub, "acme/api"),
        "the label beats the project mapping"
    );
    assert_eq!(t.links[0].title.as_deref(), Some("parent ENG-100: Harden auth"));
    assert_eq!(t.links[1].kind, TaskLinkKind::PullRequest);
    assert_eq!(t.created_at.to_rfc3339(), "2026-11-01T09:00:00+00:00");
    assert_eq!(t.raw["branchName"], "eng-123-x");

    let ops = &tasks[1];
    assert_eq!(
        (ops.kind, ops.status, ops.priority),
        (TaskKind::Task, TaskStatus::Todo, Priority::Unknown)
    );
    assert_eq!(ops.repo.as_ref().unwrap().slug(), "acme/ops", "team mapping");
}

#[tokio::test]
async fn unfiltered_pulls_ask_only_for_the_limit() {
    let server = MockServer::start().await;
    let mut billing = issue("ENG-1", "Backlog", "backlog");
    billing["project"] = json!({ "name": "billing" });
    Mock::given(method("POST"))
        .and(path("/graphql"))
        .respond_with(page(vec![billing, issue("ENG-2", "Todo", "unstarted")], Some("more")))
        .mount(&server)
        .await;
    let tasks = tracker(&server)
        .pull(&TaskQuery {
            limit: 1,
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(tasks.len(), 1);
    assert_eq!(
        tasks[0].repo.as_ref().unwrap().provider,
        ScmKind::GitLab,
        "project mapping, case-insensitive"
    );
    let sent = requests(&server).await;
    assert_eq!(sent.len(), 1, "the limit was reached on the first page");
    assert_eq!(body(&sent[0])["variables"]["first"], 1);
    assert_eq!(
        body(&sent[0])["variables"]["filter"],
        json!({ "team": { "key": { "eqIgnoreCase": "ENG" } } })
    );
}

#[tokio::test]
async fn get_accepts_identifiers_and_maps_not_found() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/graphql"))
        .and(body_partial_json(json!({ "variables": { "id": "ENG-123" } })))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({ "data": { "issue": rich_issue() } })))
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/graphql"))
        .and(body_partial_json(json!({ "variables": { "id": "ENG-404" } })))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "data": null,
            "errors": [{ "message": "Entity not found: Issue", "extensions": { "code": "INVALID_INPUT", "type": "invalid input" } }],
        })))
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/graphql"))
        .and(body_partial_json(json!({ "variables": { "id": "ENG-405" } })))
        .respond_with(ResponseTemplate::new(400).set_body_json(json!({
            "errors": [{ "message": "Entity not found", "extensions": { "code": "INVALID_INPUT" } }],
        })))
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/graphql"))
        .and(body_partial_json(json!({ "variables": { "id": "ENG-406" } })))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({ "data": { "issue": null } })))
        .mount(&server)
        .await;

    let linear = tracker(&server);
    for key in ["ENG-123", "eng-123", " ENG-123 "] {
        let task = linear.get(key).await.unwrap();
        assert_eq!(task.key(), "ENG-123", "{key}");
    }
    let sent = requests(&server).await;
    assert!(body(&sent[0])["query"].as_str().unwrap().contains("issue(id: $id)"));
    for (key, how) in [
        ("ENG-404", "graphql error"),
        ("ENG-405", "http 400"),
        ("ENG-406", "null issue"),
    ] {
        assert!(
            matches!(linear.get(key).await, Err(RoninError::NotFound { entity: "task", ref id }) if id == key),
            "{how}"
        );
    }

    let before = requests(&server).await.len();
    for bad in ["123", "ENG", "ENG-1-2", "../x", ""] {
        assert!(
            matches!(linear.get(bad).await, Err(RoninError::InvalidInput(_))),
            "{bad}"
        );
    }
    assert_eq!(
        requests(&server).await.len(),
        before,
        "invalid keys never reach the network"
    );
}

#[tokio::test]
async fn graphql_errors_become_provider_errors() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/graphql"))
        .and(body_partial_json(json!({ "variables": { "first": 2 } })))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "data": null,
            "errors": [{ "message": "Argument Validation Error", "extensions": { "code": "INVALID_INPUT" } }],
        })))
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/graphql"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "errors": [{ "message": "Rate limit exceeded", "extensions": { "code": "RATELIMITED" } }],
        })))
        .mount(&server)
        .await;

    let linear = tracker(&server);
    let error = linear
        .pull(&TaskQuery {
            statuses: vec![TaskStatus::Done],
            ..Default::default()
        })
        .await
        .unwrap_err();
    match &error {
        RoninError::Provider {
            provider,
            message,
            retryable,
            ..
        } => {
            assert_eq!(provider, "linear");
            assert!(message.contains("Argument Validation Error"), "{message}");
            assert!(!retryable);
        }
        other => panic!("expected a provider error, got {other:?}"),
    }
    let error = linear.health().await.unwrap_err();
    assert!(error.is_retryable(), "rate limits are retryable: {error:?}");
}

#[tokio::test]
async fn health_uses_the_viewer() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/graphql"))
        .and(header("authorization", KEY))
        .and(body_partial_json(
            json!({ "query": "query RoninViewer { viewer { id } }" }),
        ))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({ "data": { "viewer": { "id": "u1" } } })))
        .mount(&server)
        .await;
    tracker(&server).health().await.unwrap();
}

#[tokio::test]
async fn oauth_tokens_are_bearer_and_api_keys_can_be_forced() {
    let server = MockServer::start().await;
    let oauth = "lin_oauth_secretsecretsecret0123456789";
    Mock::given(method("POST"))
        .and(path("/graphql"))
        .and(header("authorization", format!("Bearer {oauth}").as_str()))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({ "data": { "viewer": { "id": "u1" } } })))
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/graphql"))
        .and(header("authorization", "legacy-key-without-prefix"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({ "data": { "viewer": { "id": "u2" } } })))
        .mount(&server)
        .await;
    LinearTracker::new(config(&server), Secret::new(oauth))
        .unwrap()
        .health()
        .await
        .unwrap();
    let forced = LinearConfig {
        auth: LinearAuth::ApiKey,
        ..config(&server)
    };
    LinearTracker::new(forced, Secret::new("legacy-key-without-prefix"))
        .unwrap()
        .health()
        .await
        .unwrap();
}

#[tokio::test]
async fn auth_failures_never_echo_the_key() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/graphql"))
        .respond_with(ResponseTemplate::new(400).set_body_json(json!({
            "errors": [{ "message": format!("Authentication failed for key {KEY}"), "extensions": { "code": "AUTHENTICATION_ERROR" } }],
        })))
        .mount(&server)
        .await;
    let error = tracker(&server).health().await.unwrap_err();
    let message = error.to_string();
    assert!(!message.contains(KEY), "{message}");
    assert!(message.contains("[REDACTED]") && message.contains("400"), "{message}");

    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/graphql"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "errors": [{ "message": format!("bad key {KEY}") }],
        })))
        .mount(&server)
        .await;
    let message = tracker(&server).health().await.unwrap_err().to_string();
    assert!(!message.contains(KEY), "{message}");
}
