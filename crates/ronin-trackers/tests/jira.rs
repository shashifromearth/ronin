//! `JiraTracker` against a mock Jira (wiremock): both deployments, paging, auth, retries,
//! redaction and the issue → `Task` mapping end to end.

use ronin_core::RoninError;
use ronin_core::repo::ScmKind;
use ronin_core::secret::Secret;
use ronin_core::task::{Priority, TaskKind, TaskLinkKind, TaskQuery, TaskStatus};
use ronin_core::traits::tracker::IssueTracker;
use ronin_trackers::{HttpConfig, JiraConfig, JiraDeployment, JiraTracker};
use serde_json::{Value, json};
use wiremock::matchers::{body_partial_json, header, method, path, query_param};
use wiremock::{Mock, MockServer, Request, ResponseTemplate};

const TOKEN: &str = "t0ken-secret-value";

fn fast_http() -> HttpConfig {
    HttpConfig {
        timeout_secs: 5,
        max_retries: 2,
        max_retry_wait_secs: 5,
        backoff_ms: 1,
    }
}

fn cloud(server: &MockServer) -> JiraTracker {
    let mut config = JiraConfig {
        base_url: server.uri(),
        email: Some("bot@example.com".into()),
        http: fast_http(),
        ..Default::default()
    };
    config
        .repos
        .projects
        .insert("PROJ".into(), "gitlab:acme/fallback".into());
    JiraTracker::new(config, Secret::new(TOKEN)).unwrap()
}

fn adf(content: Value) -> Value {
    json!({ "type": "doc", "version": 1, "content": content })
}

fn para(text: &str) -> Value {
    json!({ "type": "paragraph", "content": [{ "type": "text", "text": text }] })
}

fn bullets(items: &[&str]) -> Value {
    json!({ "type": "bulletList", "content": items.iter().map(|i| json!({ "type": "listItem", "content": [para(i)] })).collect::<Vec<_>>() })
}

fn issue(key: &str, status: &str, category: &str) -> Value {
    json!({
        "id": "10042",
        "key": key,
        "fields": {
            "summary": format!("Summary of {key}"),
            "status": { "name": status, "statusCategory": { "key": category } },
            "issuetype": { "name": "Task", "subtask": false },
            "project": { "key": "PROJ" },
            "created": "2026-11-01T09:00:00.000+0000",
            "updated": "2026-12-01T10:30:00.000+0000",
        }
    })
}

fn rich_issue() -> Value {
    let mut i = issue("PROJ-42", "In Review", "indeterminate");
    let fields = i["fields"].as_object_mut().unwrap();
    fields.insert("issuetype".into(), json!({ "name": "Story", "subtask": false }));
    fields.insert("priority".into(), json!({ "name": "High" }));
    fields.insert("labels".into(), json!(["backend", "repo:github:acme/api"]));
    fields.insert(
        "assignee".into(),
        json!({ "accountId": "557058:abc", "displayName": "Alice Example" }),
    );
    fields.insert(
        "reporter".into(),
        json!({ "accountId": "557058:def", "displayName": "Bob Example" }),
    );
    fields.insert(
        "description".into(),
        adf(json!([
            para("Login can be brute-forced."),
            { "type": "heading", "attrs": { "level": 3 }, "content": [{ "type": "text", "text": "Acceptance criteria" }] },
            bullets(&["Returns 429 after 5 failed attempts", "Logs the client IP"]),
        ])),
    );
    fields.insert(
        "parent".into(),
        json!({ "key": "PROJ-1", "fields": { "summary": "Harden auth" } }),
    );
    fields.insert(
        "issuelinks".into(),
        json!([{ "type": { "inward": "is blocked by", "outward": "blocks" }, "outwardIssue": { "key": "PROJ-7", "fields": { "summary": "Ship v2" } } }]),
    );
    i
}

async fn requests(server: &MockServer) -> Vec<Request> {
    server.received_requests().await.unwrap_or_default()
}

fn body(request: &Request) -> Value {
    serde_json::from_slice(&request.body).unwrap()
}

#[tokio::test]
async fn cloud_pull_pages_filters_and_maps() {
    let server = MockServer::start().await;
    // Basic base64("bot@example.com:t0ken-secret-value")
    let auth = "Basic Ym90QGV4YW1wbGUuY29tOnQwa2VuLXNlY3JldC12YWx1ZQ==";
    Mock::given(method("POST"))
        .and(path("/rest/api/3/search/jql"))
        .and(body_partial_json(json!({ "nextPageToken": "page-2" })))
        .and(header("authorization", auth))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "issues": [issue("PROJ-43", "In Progress", "indeterminate")],
            "isLast": true,
        })))
        .with_priority(1)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/rest/api/3/search/jql"))
        .and(header("authorization", auth))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "issues": [rich_issue(), issue("PROJ-44", "Waiting for vendor", "indeterminate")],
            "nextPageToken": "page-2",
            "isLast": false,
        })))
        .mount(&server)
        .await;

    let query = TaskQuery {
        project: Some("PROJ".into()),
        statuses: vec![TaskStatus::InReview, TaskStatus::InProgress],
        ..Default::default()
    };
    let tasks = cloud(&server).pull(&query).await.unwrap();
    assert_eq!(
        tasks.iter().map(|t| t.key()).collect::<Vec<_>>(),
        ["PROJ-42", "PROJ-43"],
        "PROJ-44 is blocked"
    );

    let sent = requests(&server).await;
    assert_eq!(sent.len(), 2);
    let first = body(&sent[0]);
    assert_eq!(
        first["jql"],
        "project = \"PROJ\" AND statusCategory in (4) ORDER BY updated DESC"
    );
    assert_eq!(first["maxResults"], 100, "post-filtered queries page at full size");
    assert!(first["fields"].as_array().unwrap().contains(&json!("issuelinks")));

    let t = &tasks[0];
    assert_eq!(t.title, "Summary of PROJ-42");
    assert_eq!(
        (t.kind, t.status, t.raw_status.as_str()),
        (TaskKind::Story, TaskStatus::InReview, "In Review")
    );
    assert_eq!(t.priority, Priority::High);
    assert_eq!(t.assignee.as_deref(), Some("Alice Example"));
    assert_eq!(t.reporter.as_deref(), Some("Bob Example"));
    assert_eq!(
        t.external.url.as_deref(),
        Some(format!("{}/browse/PROJ-42", server.uri()).as_str())
    );
    assert!(
        t.description
            .starts_with("Login can be brute-forced.\n\n### Acceptance criteria\n\n- Returns 429")
    );
    assert_eq!(
        t.acceptance_criteria,
        ["Returns 429 after 5 failed attempts", "Logs the client IP"]
    );
    let repo = t.repo.as_ref().unwrap();
    assert_eq!(
        (repo.provider, repo.slug().as_str()),
        (ScmKind::GitHub, "acme/api"),
        "the label beats the project mapping"
    );
    assert_eq!(t.created_at.to_rfc3339(), "2026-11-01T09:00:00+00:00");
    let titles: Vec<&str> = t.links.iter().filter_map(|l| l.title.as_deref()).collect();
    assert_eq!(titles, ["parent PROJ-1: Harden auth", "blocks PROJ-7: Ship v2"]);
    assert_eq!(t.raw["key"], "PROJ-42");

    let fallback = &tasks[1];
    assert_eq!(
        fallback.repo.as_ref().unwrap().provider,
        ScmKind::GitLab,
        "no label: the project mapping applies"
    );
    assert!(fallback.acceptance_criteria.is_empty());
}

#[tokio::test]
async fn unfiltered_pulls_ask_only_for_the_limit_and_skip_broken_issues() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/rest/api/3/search/jql"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "issues": [{ "fields": {} }, issue("PROJ-1", "To Do", "new"), issue("PROJ-2", "To Do", "new")],
            "nextPageToken": "more",
        })))
        .mount(&server)
        .await;

    let tasks = cloud(&server)
        .pull(&TaskQuery {
            limit: 1,
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(tasks.iter().map(|t| t.key()).collect::<Vec<_>>(), ["PROJ-1"]);
    let sent = requests(&server).await;
    assert_eq!(sent.len(), 1, "the limit was reached on the first page");
    assert_eq!(body(&sent[0])["maxResults"], 1);
    assert_eq!(
        body(&sent[0])["jql"],
        "updated >= -90d ORDER BY updated DESC",
        "never unbounded"
    );
}

#[tokio::test]
async fn data_center_uses_offsets_bearer_tokens_and_context_paths() {
    let server = MockServer::start().await;
    let page = |start: u64, issues: Vec<Value>| {
        ResponseTemplate::new(200)
            .set_body_json(json!({ "startAt": start, "maxResults": 2, "total": 3, "issues": issues }))
    };
    let mut wiki = issue("OPS-9", "Open", "new");
    wiki["fields"]["description"] =
        json!("Rotate the certs.\n\nh3. Acceptance criteria\n# new cert deployed\n# old cert revoked");
    wiki["fields"]["issuetype"] = json!({ "name": "Bug" });
    Mock::given(method("POST"))
        .and(path("/jira/rest/api/2/search"))
        .and(header("authorization", format!("Bearer {TOKEN}").as_str()))
        .and(body_partial_json(json!({ "startAt": 2 })))
        .respond_with(page(2, vec![issue("OPS-7", "Closed", "done")]))
        .with_priority(1)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/jira/rest/api/2/search"))
        .and(header("authorization", format!("Bearer {TOKEN}").as_str()))
        .respond_with(page(0, vec![wiki, issue("OPS-8", "In Progress", "indeterminate")]))
        .mount(&server)
        .await;

    let mut config = JiraConfig {
        base_url: format!("{}/jira", server.uri()),
        deployment: JiraDeployment::DataCenter,
        default_project: Some("OPS".into()),
        page_size: 2,
        http: fast_http(),
        ..Default::default()
    };
    config.repos.default = Some("azure_repos:acme/platform/infra".into());
    let jira = JiraTracker::new(config, Secret::new(TOKEN)).unwrap();
    let tasks = jira.pull(&TaskQuery::default()).await.unwrap();

    assert_eq!(
        tasks.iter().map(|t| t.key()).collect::<Vec<_>>(),
        ["OPS-9", "OPS-8", "OPS-7"]
    );
    assert_eq!(
        body(&requests(&server).await[0])["jql"],
        "project = \"OPS\" ORDER BY updated DESC"
    );
    let wiki = &tasks[0];
    assert_eq!((wiki.kind, wiki.status), (TaskKind::Bug, TaskStatus::Todo));
    assert_eq!(wiki.acceptance_criteria, ["new cert deployed", "old cert revoked"]);
    assert_eq!(wiki.repo.as_ref().unwrap().provider, ScmKind::AzureRepos);
    assert_eq!(
        wiki.external.url.as_deref(),
        Some(format!("{}/jira/browse/OPS-9", server.uri()).as_str())
    );
    assert_eq!(tasks[2].status, TaskStatus::Done);
}

#[tokio::test]
async fn get_adds_remote_links_and_maps_404_to_not_found() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/rest/api/3/issue/PROJ-42"))
        .and(query_param("fields", "summary,description,issuetype,status,resolution,priority,labels,assignee,reporter,created,updated,issuelinks,components,parent,project"))
        .respond_with(ResponseTemplate::new(200).set_body_json(rich_issue()))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/rest/api/3/issue/PROJ-42/remotelink"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!([
            { "id": 1, "object": { "url": "https://github.com/acme/api/pull/17", "title": "PR #17: login rate limit" } },
            { "id": 2, "object": { "url": "https://acme.atlassian.net/wiki/spaces/ENG/pages/1", "title": "Design" } },
        ])))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/rest/api/3/issue/PROJ-404"))
        .respond_with(ResponseTemplate::new(404).set_body_json(json!({ "errorMessages": ["Issue does not exist"] })))
        .mount(&server)
        .await;

    let jira = cloud(&server);
    let task = jira.get("proj-42").await.unwrap();
    let pr = task.links.iter().find(|l| l.kind == TaskLinkKind::PullRequest).unwrap();
    assert_eq!(pr.url, "https://github.com/acme/api/pull/17");
    assert!(task.links.iter().any(|l| l.kind == TaskLinkKind::Doc));

    assert!(matches!(
        jira.get("PROJ-404").await,
        Err(RoninError::NotFound { entity: "task", .. })
    ));

    let before = requests(&server).await.len();
    assert!(matches!(
        jira.get("../../admin").await,
        Err(RoninError::InvalidInput(_))
    ));
    assert_eq!(
        requests(&server).await.len(),
        before,
        "invalid keys never reach the network"
    );
}

#[tokio::test]
async fn get_survives_missing_remote_link_permission() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/rest/api/3/issue/PROJ-42"))
        .respond_with(ResponseTemplate::new(200).set_body_json(rich_issue()))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/rest/api/3/issue/PROJ-42/remotelink"))
        .respond_with(ResponseTemplate::new(403))
        .mount(&server)
        .await;
    let task = cloud(&server).get("PROJ-42").await.unwrap();
    assert_eq!(task.links.len(), 2, "issue links only");
}

#[tokio::test]
async fn retries_rate_limits_within_bounds() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/rest/api/3/myself"))
        .respond_with(ResponseTemplate::new(429).insert_header("retry-after", "0"))
        .up_to_n_times(2)
        .with_priority(1)
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/rest/api/3/myself"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({ "accountId": "x" })))
        .mount(&server)
        .await;
    cloud(&server).health().await.unwrap();
    assert_eq!(requests(&server).await.len(), 3);
}

#[tokio::test]
async fn long_retry_after_is_left_to_the_scheduler() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/rest/api/3/myself"))
        .respond_with(ResponseTemplate::new(429).insert_header("retry-after", "3600"))
        .mount(&server)
        .await;
    let error = cloud(&server).health().await.unwrap_err();
    assert!(
        matches!(
            error,
            RoninError::Provider {
                status: Some(429),
                retryable: true,
                ..
            }
        ),
        "{error:?}"
    );
    assert_eq!(requests(&server).await.len(), 1, "no in-process hour-long sleep");
}

#[tokio::test]
async fn auth_failures_are_not_retried_and_never_echo_the_token() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/rest/api/3/myself"))
        .respond_with(
            ResponseTemplate::new(401)
                .set_body_json(json!({ "errorMessages": [format!("token {TOKEN} is not valid")] })),
        )
        .mount(&server)
        .await;
    let error = cloud(&server).health().await.unwrap_err();
    let message = error.to_string();
    assert!(!message.contains(TOKEN), "{message}");
    assert!(
        message.contains("[REDACTED]") && message.contains("401") && message.contains("check the credentials"),
        "{message}"
    );
    assert!(!error.is_retryable());
    assert_eq!(requests(&server).await.len(), 1);
}
