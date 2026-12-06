//! `GitHubIssuesTracker` against a mock GitHub API (wiremock): listing and paging, pull requests
//! skipped, search, keys, not-found, headers and redaction.

use ronin_core::RoninError;
use ronin_core::repo::ScmKind;
use ronin_core::secret::Secret;
use ronin_core::task::{Priority, TaskKind, TaskQuery, TaskStatus};
use ronin_core::traits::tracker::IssueTracker;
use ronin_trackers::{GitHubIssuesConfig, GitHubIssuesTracker, HttpConfig};
use serde_json::{Value, json};
use wiremock::matchers::{header, method, path, query_param, query_param_is_missing};
use wiremock::{Mock, MockServer, Request, ResponseTemplate};

const TOKEN: &str = "ghp_secretsecretsecretsecret0123456789";

fn fast_http() -> HttpConfig {
    HttpConfig {
        timeout_secs: 5,
        max_retries: 1,
        max_retry_wait_secs: 5,
        backoff_ms: 1,
    }
}

fn tracker(server: &MockServer, repos: &[&str]) -> GitHubIssuesTracker {
    let config = GitHubIssuesConfig {
        api_url: server.uri(),
        repos: repos.iter().map(|r| (*r).to_string()).collect(),
        page_size: 2,
        http: fast_http(),
        ..Default::default()
    };
    GitHubIssuesTracker::new(config, Secret::new(TOKEN)).unwrap()
}

fn issue(server: &MockServer, repo: &str, number: u64, labels: &[&str]) -> Value {
    json!({
        "number": number,
        "title": format!("Issue {number}"),
        "state": "open",
        "state_reason": null,
        "html_url": format!("https://github.com/{repo}/issues/{number}"),
        "repository_url": format!("{}/repos/{repo}", server.uri()),
        "labels": labels.iter().map(|l| json!({ "id": 1, "name": l })).collect::<Vec<_>>(),
        "user": { "login": "reporter" },
        "assignee": null,
        "assignees": [],
        "body": null,
        "created_at": "2026-11-01T09:00:00Z",
        "updated_at": format!("2026-12-0{}T10:00:00Z", number % 9 + 1),
    })
}

fn pull_request(server: &MockServer, repo: &str, number: u64) -> Value {
    let mut pr = issue(server, repo, number, &[]);
    pr["pull_request"] = json!({ "url": "x", "html_url": format!("https://github.com/{repo}/pull/{number}") });
    pr
}

async fn requests(server: &MockServer) -> Vec<Request> {
    server.received_requests().await.unwrap_or_default()
}

fn param(request: &Request, name: &str) -> Option<String> {
    request
        .url
        .query_pairs()
        .find(|(k, _)| k == name)
        .map(|(_, v)| v.into_owned())
}

#[tokio::test]
async fn pull_pages_skips_pull_requests_and_maps() {
    let server = MockServer::start().await;
    let mut rich = issue(&server, "acme/api", 17, &["Bug", "P1", "in progress", "repo:ignored"]);
    rich["body"] = json!(
        "Login can be brute-forced.\n\n## Acceptance Criteria\n- [ ] Returns 429 after 5 tries\n- [x] Logs the IP\n\n## Notes\nnone"
    );
    rich["assignee"] = json!({ "login": "alice" });
    rich["assignees"] = json!([{ "login": "alice" }]);

    Mock::given(method("GET"))
        .and(path("/repos/acme/api/issues"))
        .and(query_param("page", "1"))
        .and(header("authorization", format!("Bearer {TOKEN}").as_str()))
        .and(header("accept", "application/vnd.github+json"))
        .and(header("x-github-api-version", "2022-11-28"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!([rich, pull_request(&server, "acme/api", 16)])))
        .mount(&server)
        .await;
    let mut closed = issue(&server, "acme/api", 12, &["enhancement"]);
    closed["state"] = json!("closed");
    closed["state_reason"] = json!("not_planned");
    Mock::given(method("GET"))
        .and(path("/repos/acme/api/issues"))
        .and(query_param("page", "2"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!([closed])))
        .mount(&server)
        .await;

    let since = chrono::DateTime::parse_from_rfc3339("2026-11-15T08:00:00Z")
        .unwrap()
        .with_timezone(&chrono::Utc);
    let query = TaskQuery {
        labels: vec!["bug".into(), "backend".into()],
        assignee: Some("alice".into()),
        updated_since: Some(since),
        ..Default::default()
    };
    let tasks = tracker(&server, &["acme/api"]).pull(&query).await.unwrap();
    assert_eq!(
        tasks.iter().map(|t| t.key()).collect::<Vec<_>>(),
        ["acme/api#17", "acme/api#12"],
        "the pull request is skipped"
    );

    let sent = requests(&server).await;
    assert_eq!(sent.len(), 2, "a short second page ends paging");
    let first = &sent[0];
    assert_eq!(param(first, "state").as_deref(), Some("all"));
    assert_eq!(param(first, "labels").as_deref(), Some("bug,backend"));
    assert_eq!(param(first, "assignee").as_deref(), Some("alice"));
    assert_eq!(param(first, "since").as_deref(), Some("2026-11-15T08:00:00Z"));
    assert_eq!(param(first, "per_page").as_deref(), Some("2"));
    assert_eq!(param(first, "sort").as_deref(), Some("updated"));
    assert_eq!(param(first, "direction").as_deref(), Some("desc"));

    let t = &tasks[0];
    assert_eq!(t.title, "Issue 17");
    assert_eq!(
        (t.kind, t.status, t.raw_status.as_str()),
        (TaskKind::Bug, TaskStatus::InProgress, "in progress")
    );
    assert_eq!(t.priority, Priority::High);
    assert_eq!(t.labels, ["Bug", "P1", "in progress", "repo:ignored"]);
    assert_eq!(t.assignee.as_deref(), Some("alice"));
    assert_eq!(t.reporter.as_deref(), Some("reporter"));
    assert_eq!(t.acceptance_criteria, ["Returns 429 after 5 tries", "Logs the IP"]);
    assert!(t.description.starts_with("Login can be brute-forced."));
    assert_eq!(t.external.url.as_deref(), Some("https://github.com/acme/api/issues/17"));
    let repo = t.repo.as_ref().unwrap();
    assert_eq!(
        (repo.provider, repo.slug().as_str()),
        (ScmKind::GitHub, "acme/api"),
        "the issue's own repository"
    );
    assert_eq!(t.created_at.to_rfc3339(), "2026-11-01T09:00:00+00:00");
    assert_eq!(t.raw["number"], 17);

    let c = &tasks[1];
    assert_eq!(
        (c.kind, c.status, c.raw_status.as_str()),
        (TaskKind::Story, TaskStatus::Cancelled, "closed (not_planned)")
    );
}

#[tokio::test]
async fn status_filters_pick_the_state_and_post_filter() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/repos/acme/api/issues"))
        .and(query_param("state", "open"))
        .and(query_param("page", "1"))
        .and(query_param_is_missing("labels"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!([
            issue(&server, "acme/api", 1, &["blocked"]),
            issue(&server, "acme/api", 2, &[]),
        ])))
        .with_priority(1)
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!([])))
        .mount(&server)
        .await;
    let query = TaskQuery {
        statuses: vec![TaskStatus::Todo],
        ..Default::default()
    };
    let tasks = tracker(&server, &["acme/api"]).pull(&query).await.unwrap();
    assert_eq!(tasks.iter().map(|t| t.key()).collect::<Vec<_>>(), ["acme/api#2"]);
}

#[tokio::test]
async fn several_repos_merge_by_update_time_and_me_resolves() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/user"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({ "login": "ronin-bot" })))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/repos/acme/api/issues"))
        .and(query_param("assignee", "ronin-bot"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!([issue(&server, "acme/api", 1, &[])])))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/repos/acme/web/issues"))
        .and(query_param("assignee", "ronin-bot"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!([issue(&server, "acme/web", 5, &[])])))
        .mount(&server)
        .await;
    let tasks = tracker(&server, &["acme/api", "acme/web"])
        .pull(&TaskQuery {
            assignee: Some("me".into()),
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(
        tasks.iter().map(|t| t.key()).collect::<Vec<_>>(),
        ["acme/web#5", "acme/api#1"],
        "newest first across repositories"
    );
}

#[tokio::test]
async fn raw_queries_use_search_scoped_to_repos() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/search/issues"))
        .and(query_param("q", "is:issue repo:acme/api crash in:title"))
        .and(query_param("page", "1"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "total_count": 3,
            "incomplete_results": false,
            "items": [issue(&server, "acme/api", 3, &["chore"]), pull_request(&server, "acme/api", 4)],
        })))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/search/issues"))
        .and(query_param("page", "2"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "total_count": 3,
            "items": [issue(&server, "acme/api", 5, &["spike"])],
        })))
        .mount(&server)
        .await;
    let tasks = tracker(&server, &["acme/api"])
        .pull(&TaskQuery {
            raw: Some("crash in:title".into()),
            ..Default::default()
        })
        .await
        .unwrap();
    let got: Vec<_> = tasks.iter().map(|t| (t.key(), t.kind)).collect();
    assert_eq!(got, [("acme/api#3", TaskKind::Chore), ("acme/api#5", TaskKind::Spike)]);
    let sent = requests(&server).await;
    assert_eq!(param(&sent[0], "sort").as_deref(), Some("updated"));
    assert_eq!(param(&sent[0], "order").as_deref(), Some("desc"));
}

#[tokio::test]
async fn get_parses_keys_and_maps_not_found() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/repos/acme/api/issues/17"))
        .respond_with(ResponseTemplate::new(200).set_body_json(issue(&server, "acme/api", 17, &[])))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/repos/acme/web/issues/3"))
        .respond_with(ResponseTemplate::new(200).set_body_json(issue(&server, "acme/web", 3, &[])))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/repos/acme/api/issues/16"))
        .respond_with(ResponseTemplate::new(200).set_body_json(pull_request(&server, "acme/api", 16)))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/repos/acme/api/issues/404"))
        .respond_with(ResponseTemplate::new(404).set_body_json(json!({ "message": "Not Found" })))
        .mount(&server)
        .await;

    let single = tracker(&server, &["acme/api"]);
    for key in ["acme/api#17", "#17", "17", "github:acme/api#17"] {
        assert_eq!(single.get(key).await.unwrap().key(), "acme/api#17", "{key}");
    }
    assert_eq!(single.get("acme/web#3").await.unwrap().key(), "acme/web#3");
    assert!(matches!(
        single.get("acme/api#404").await,
        Err(RoninError::NotFound { entity: "task", ref id }) if id == "acme/api#404"
    ));
    assert!(
        matches!(single.get("#16").await, Err(RoninError::NotFound { .. })),
        "a pull request is not an issue"
    );

    let several = tracker(&server, &["acme/api", "acme/web"]);
    let before = requests(&server).await.len();
    for bad in ["#17", "17", "acme#1", "../../x#1", "PROJ-1"] {
        assert!(
            matches!(several.get(bad).await, Err(RoninError::InvalidInput(_))),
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
async fn health_and_redacted_auth_failures() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/rate_limit"))
        .and(header("authorization", format!("Bearer {TOKEN}").as_str()))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({ "resources": {} })))
        .mount(&server)
        .await;
    tracker(&server, &[]).health().await.unwrap();

    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .respond_with(
            ResponseTemplate::new(401).set_body_json(json!({ "message": format!("Bad credentials: {TOKEN}") })),
        )
        .mount(&server)
        .await;
    let error = tracker(&server, &["acme/api"]).health().await.unwrap_err();
    let message = error.to_string();
    assert!(!message.contains(TOKEN), "{message}");
    assert!(message.contains("401") && message.contains("[REDACTED]"), "{message}");
    let error = tracker(&server, &["acme/api"])
        .pull(&TaskQuery::default())
        .await
        .unwrap_err();
    assert!(!error.to_string().contains(TOKEN));
}

#[tokio::test]
async fn pulls_need_a_repository() {
    let server = MockServer::start().await;
    let gh = tracker(&server, &[]);
    assert!(matches!(
        gh.pull(&TaskQuery::default()).await,
        Err(RoninError::Config(_))
    ));
    assert!(matches!(
        gh.pull(&TaskQuery {
            raw: Some("crash".into()),
            ..Default::default()
        })
        .await,
        Err(RoninError::InvalidInput(_))
    ));
    assert!(requests(&server).await.is_empty());
}
