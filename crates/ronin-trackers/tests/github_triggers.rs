//! `GitHubTriggers` against a mock GitHub API (wiremock): comments and label events since a
//! time, pull requests told apart, edited comments and other events ignored, paging stops at the
//! window, one broken repository does not hide the others, `whoami`.

use chrono::{DateTime, Utc};
use ronin_core::secret::Secret;
use ronin_core::traits::trigger::{TriggerKind, TriggerSource};
use ronin_trackers::{GitHubTriggers, GitHubTriggersConfig, HttpConfig};
use serde_json::{Value, json};
use wiremock::matchers::{header, method, path, query_param};
use wiremock::{Mock, MockServer, ResponseTemplate};

const TOKEN: &str = "ghp_secretsecretsecretsecret0123456789";

fn source(server: &MockServer, repos: &[&str], max_pages: u32) -> GitHubTriggers {
    let config = GitHubTriggersConfig {
        api_url: server.uri(),
        repos: repos.iter().map(|r| (*r).to_string()).collect(),
        max_pages,
        http: HttpConfig {
            timeout_secs: 5,
            max_retries: 0,
            max_retry_wait_secs: 1,
            backoff_ms: 1,
        },
    };
    GitHubTriggers::new(config, Secret::new(TOKEN)).unwrap()
}

fn at(s: &str) -> DateTime<Utc> {
    s.parse().unwrap()
}

fn comment(id: u64, number: u64, pull: bool, user: &str, assoc: &str, body: &str, created: &str) -> Value {
    let kind = if pull { "pull" } else { "issues" };
    json!({
        "id": id,
        "html_url": format!("https://github.com/acme/api/{kind}/{number}#issuecomment-{id}"),
        "issue_url": format!("https://api.github.com/repos/acme/api/issues/{number}"),
        "user": { "login": user, "type": "User" },
        "body": body,
        "author_association": assoc,
        "created_at": created,
        "updated_at": "2026-12-05T10:30:00Z",
    })
}

fn labeled(id: u64, number: u64, pull: bool, actor: &str, label: &str, created: &str) -> Value {
    let mut issue = json!({ "number": number, "html_url": format!("https://github.com/acme/api/issues/{number}") });
    if pull {
        issue["pull_request"] = json!({ "url": "x" });
    }
    json!({
        "id": id,
        "event": "labeled",
        "actor": { "login": actor },
        "label": { "name": label, "color": "ededed" },
        "issue": issue,
        "created_at": created,
    })
}

#[tokio::test]
async fn reads_comments_and_labels_since_a_time() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/repos/acme/api/issues/comments"))
        .and(query_param("since", "2026-12-05T10:00:00Z"))
        .and(query_param("sort", "created"))
        .and(header("authorization", format!("Bearer {TOKEN}").as_str()))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!([
            comment(900, 3, false, "old-edit", "OWNER", "/ronin fix", "2026-11-01T00:00:00Z"),
            comment(901, 17, false, "alice", "OWNER", "/ronin fix", "2026-12-05T10:05:00Z"),
            comment(
                902,
                21,
                true,
                "bob",
                "CONTRIBUTOR",
                "/ronin review",
                "2026-12-05T10:06:00Z"
            ),
        ])))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/repos/acme/api/issues/events"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!([
            labeled(51, 19, false, "alice", "ronin:triage", "2026-12-05T10:07:00Z"),
            { "id": 50, "event": "closed", "actor": { "login": "alice" }, "issue": { "number": 4 }, "created_at": "2026-12-05T10:04:00Z" },
            labeled(49, 22, true, "carol", "ronin:review", "2026-12-05T10:01:00Z"),
            labeled(10, 2, false, "alice", "ronin:fix", "2026-12-04T09:00:00Z"),
        ])))
        .mount(&server)
        .await;

    let events = source(&server, &["acme/api"], 3)
        .poll(at("2026-12-05T10:00:00Z"))
        .await
        .unwrap();
    let summary: Vec<_> = events
        .iter()
        .map(|e| {
            (
                e.id.as_str(),
                e.kind,
                e.number,
                e.is_pull_request,
                e.actor.as_str(),
                e.actor_has_access,
                e.text.as_str(),
            )
        })
        .collect();
    assert_eq!(
        summary,
        vec![
            (
                "github:acme/api/event/49",
                TriggerKind::Label,
                22,
                true,
                "carol",
                true,
                "ronin:review"
            ),
            (
                "github:acme/api/comment/901",
                TriggerKind::Comment,
                17,
                false,
                "alice",
                true,
                "/ronin fix"
            ),
            (
                "github:acme/api/comment/902",
                TriggerKind::Comment,
                21,
                true,
                "bob",
                false,
                "/ronin review"
            ),
            (
                "github:acme/api/event/51",
                TriggerKind::Label,
                19,
                false,
                "alice",
                true,
                "ronin:triage"
            ),
        ],
        "oldest first; the edited old comment, other events and events before the window are left out"
    );
    assert_eq!(events[1].key(), "acme/api#17");
    assert!(events[1].url.ends_with("#issuecomment-901"));
}

#[tokio::test]
async fn pages_until_the_window_or_max_pages() {
    let server = MockServer::start().await;
    let page = |first: u64| -> Vec<Value> {
        (0..100)
            .map(|i| labeled(first - i, 7, false, "alice", "bug", "2026-12-05T11:00:00Z"))
            .collect()
    };
    Mock::given(method("GET"))
        .and(path("/repos/acme/api/issues/comments"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!([])))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/repos/acme/api/issues/events"))
        .and(query_param("page", "1"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!(page(1000))))
        .expect(2)
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/repos/acme/api/issues/events"))
        .and(query_param("page", "2"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!(page(900))))
        .expect(1)
        .mount(&server)
        .await;
    // max_pages 2 stops after page 2; max_pages 1 after page 1.
    let events = source(&server, &["acme/api"], 2)
        .poll(at("2026-12-05T10:00:00Z"))
        .await
        .unwrap();
    assert_eq!(events.len(), 200);
    let events = source(&server, &["acme/api"], 1)
        .poll(at("2026-12-05T10:00:00Z"))
        .await
        .unwrap();
    assert_eq!(events.len(), 100);
}

#[tokio::test]
async fn one_broken_repository_does_not_hide_the_others() {
    let server = MockServer::start().await;
    for (endpoint, body) in [
        ("comments", json!([])),
        (
            "events",
            json!([labeled(5, 1, false, "alice", "ronin:fix", "2026-12-05T10:10:00Z")]),
        ),
    ] {
        Mock::given(method("GET"))
            .and(path(format!("/repos/acme/api/issues/{endpoint}")))
            .respond_with(ResponseTemplate::new(200).set_body_json(body))
            .mount(&server)
            .await;
    }
    Mock::given(method("GET"))
        .and(path("/repos/acme/gone/issues/comments"))
        .respond_with(ResponseTemplate::new(404).set_body_json(json!({ "message": "Not Found" })))
        .mount(&server)
        .await;
    let since = at("2026-12-05T10:00:00Z");
    let events = source(&server, &["acme/gone", "acme/api"], 1)
        .poll(since)
        .await
        .unwrap();
    assert_eq!(events.len(), 1);
    let err = source(&server, &["acme/gone"], 1)
        .poll(since)
        .await
        .unwrap_err()
        .to_string();
    assert!(err.contains("404"), "{err}");
    assert!(!err.contains(TOKEN));
}

#[tokio::test]
async fn whoami_is_the_token_owner() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/user"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({ "login": "alice", "id": 1 })))
        .mount(&server)
        .await;
    assert_eq!(source(&server, &["acme/api"], 1).whoami().await.unwrap(), "alice");
}
