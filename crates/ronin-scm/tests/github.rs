//! GitHubScm's API half against a mock GitHub.

use ronin_core::RoninError;
use ronin_core::policy::Approval;
use ronin_core::repo::{RepoRef, ScmKind};
use ronin_core::secret::Secret;
use ronin_core::traits::scm::{ChecksState, PrRequest, PrState, ReviewState, ScmProvider};
use ronin_http::HttpConfig;
use ronin_scm::{GitHubConfig, GitHubScm, LocalGit, LocalGitConfig};
use serde_json::{Value, json};
use wiremock::matchers::{body_partial_json, header, method, path, path_regex, query_param};
use wiremock::{Mock, MockServer, ResponseTemplate};

const TOKEN: &str = "ghp_testtokenvalue0123456789abcdefghij";
const BRANCH: &str = "ronin/feat/proj-42-add-login-rate-limit";

fn repo() -> RepoRef {
    RepoRef::new(ScmKind::GitHub, "acme", "api")
}

fn scm(server: &MockServer) -> GitHubScm {
    let git = LocalGit::new(LocalGitConfig {
        workspace: std::env::temp_dir().join("ronin-scm-github-tests"),
        ..Default::default()
    })
    .unwrap();
    let config = GitHubConfig {
        api_url: server.uri(),
        http: HttpConfig {
            max_retries: 1,
            backoff_ms: 10,
            max_retry_wait_secs: 5,
            ..Default::default()
        },
        max_found: 10,
    };
    GitHubScm::new(config, Secret::new(TOKEN), git).unwrap()
}

fn pull(number: u64, head: &str, title: &str, draft: bool) -> Value {
    json!({
        "number": number,
        "node_id": format!("PR_node{number}"),
        "html_url": format!("https://github.com/acme/api/pull/{number}"),
        "title": title,
        "body": format!("Body of #{number}"),
        "state": "open",
        "draft": draft,
        "head": { "ref": head, "sha": format!("sha{number}") },
        "base": { "ref": "main", "sha": "base" },
        "user": { "login": "ronin-bot" },
        "created_at": "2026-12-01T10:00:00Z",
        "updated_at": "2026-12-02T10:00:00Z",
        "merged_at": null,
        "requested_reviewers": [{ "login": "alice" }]
    })
}

/// Checks and reviews for any commit/PR: one check run still going, no reviews yet.
async fn live_state(server: &MockServer) {
    Mock::given(method("GET"))
        .and(path_regex(r"^/repos/acme/api/commits/[^/]+/check-runs$"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "total_count": 1,
            "check_runs": [{ "status": "in_progress", "conclusion": null }]
        })))
        .mount(server)
        .await;
    Mock::given(method("GET"))
        .and(path_regex(r"^/repos/acme/api/commits/[^/]+/status$"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({ "state": "pending", "total_count": 0 })))
        .mount(server)
        .await;
    Mock::given(method("GET"))
        .and(path_regex(r"^/repos/acme/api/pulls/\d+/reviews$"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!([])))
        .mount(server)
        .await;
}

async fn no_open_pr(server: &MockServer) {
    Mock::given(method("GET"))
        .and(path("/repos/acme/api/pulls"))
        .and(query_param("head", format!("acme:{BRANCH}")))
        .and(query_param("state", "open"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!([])))
        .mount(server)
        .await;
}

fn request() -> PrRequest {
    PrRequest {
        repo: repo(),
        head: BRANCH.into(),
        base: "main".into(),
        title: "feat(auth): limit failed logins to 5 per minute".into(),
        body: "## What\nLimits logins.".into(),
        labels: vec!["ronin".into(), "ronin".into(), " ".into()],
    }
}

#[tokio::test]
async fn opens_a_labelled_draft_with_live_state() {
    let server = MockServer::start().await;
    no_open_pr(&server).await;
    live_state(&server).await;
    Mock::given(method("POST"))
        .and(path("/repos/acme/api/pulls"))
        .and(header("authorization", format!("Bearer {TOKEN}").as_str()))
        .and(header("x-github-api-version", "2022-11-28"))
        .and(header("accept", "application/vnd.github+json"))
        .and(body_partial_json(
            json!({ "draft": true, "head": BRANCH, "base": "main", "body": "## What\nLimits logins." }),
        ))
        .respond_with(ResponseTemplate::new(201).set_body_json(pull(
            7,
            BRANCH,
            "feat(auth): limit failed logins",
            true,
        )))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/repos/acme/api/issues/7/labels"))
        .and(body_partial_json(json!({ "labels": ["ronin"] })))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!([{ "name": "ronin" }])))
        .expect(1)
        .mount(&server)
        .await;

    let pr = scm(&server).open_pull_request(&request()).await.unwrap();
    assert_eq!((pr.number, pr.state), (7, PrState::Draft));
    assert_eq!(
        (pr.checks, pr.review),
        (ChecksState::Pending, ReviewState::ReviewRequired)
    );
    assert_eq!((pr.head.as_str(), pr.base.as_str()), (BRANCH, "main"));
    assert_eq!(pr.url, "https://github.com/acme/api/pull/7");
    assert_eq!(pr.author.as_deref(), Some("ronin-bot"));
}

#[tokio::test]
async fn reopening_returns_the_open_pr() {
    let server = MockServer::start().await;
    live_state(&server).await;
    Mock::given(method("GET"))
        .and(path("/repos/acme/api/pulls"))
        .and(query_param("head", format!("acme:{BRANCH}")))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!([pull(7, BRANCH, "feat: x", true)])))
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/repos/acme/api/pulls"))
        .respond_with(ResponseTemplate::new(201))
        .expect(0)
        .mount(&server)
        .await;

    let pr = scm(&server).open_pull_request(&request()).await.unwrap();
    assert_eq!(pr.number, 7);
}

#[tokio::test]
async fn never_falls_back_to_a_ready_pr() {
    let server = MockServer::start().await;
    no_open_pr(&server).await;
    Mock::given(method("POST"))
        .and(path("/repos/acme/api/pulls"))
        .respond_with(ResponseTemplate::new(422).set_body_json(json!({
            "message": "Validation Failed",
            "errors": [{ "resource": "PullRequest", "code": "custom", "message": "Draft pull requests are not supported in this repository." }]
        })))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path_regex("labels$"))
        .respond_with(ResponseTemplate::new(200))
        .expect(0)
        .mount(&server)
        .await;

    let err = scm(&server).open_pull_request(&request()).await.unwrap_err();
    assert!(matches!(err, RoninError::Unsupported(_)), "{err}");
    assert!(err.to_string().contains("never opens a ready one"), "{err}");
    let posts = server
        .received_requests()
        .await
        .unwrap()
        .iter()
        .filter(|r| r.method.as_str() == "POST")
        .count();
    assert_eq!(posts, 1, "no second attempt without `draft`");
}

#[tokio::test]
async fn finds_by_branch_title_and_search_newest_first() {
    let server = MockServer::start().await;
    live_state(&server).await;
    Mock::given(method("GET"))
        .and(path("/repos/acme/api/pulls"))
        .and(query_param("state", "all"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!([
            pull(9, "chore/deps", "chore: bump deps", false),
            pull(7, BRANCH, "feat(auth): limit failed logins", true),
        ])))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/search/issues"))
        .and(query_param("q", "repo:acme/api is:pr \"PROJ-42\""))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({ "items": [{ "number": 7 }, { "number": 2 }] })))
        .expect(1)
        .mount(&server)
        .await;
    let mut old = pull(2, "proj-42-first-try", "PROJ-42 first try", false);
    old["state"] = json!("closed");
    old["merged_at"] = json!("2026-11-01T10:00:00Z");
    Mock::given(method("GET"))
        .and(path("/repos/acme/api/pulls/2"))
        .respond_with(ResponseTemplate::new(200).set_body_json(old))
        .expect(1)
        .mount(&server)
        .await;

    let found = scm(&server).find_pull_requests(&repo(), "PROJ-42").await.unwrap();
    let got: Vec<(u64, PrState)> = found.iter().map(|p| (p.number, p.state)).collect();
    assert_eq!(got, vec![(7, PrState::Draft), (2, PrState::Merged)]);
}

#[tokio::test]
async fn search_outages_do_not_hide_recent_prs() {
    let server = MockServer::start().await;
    live_state(&server).await;
    Mock::given(method("GET"))
        .and(path("/repos/acme/api/pulls"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!([pull(7, BRANCH, "feat: x", true)])))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/search/issues"))
        .respond_with(ResponseTemplate::new(422).set_body_json(json!({ "message": "Validation Failed" })))
        .mount(&server)
        .await;
    let found = scm(&server).find_pull_requests(&repo(), "proj-42").await.unwrap();
    assert_eq!(found.iter().map(|p| p.number).collect::<Vec<_>>(), vec![7]);
}

#[tokio::test]
async fn only_a_human_marks_ready_and_it_uses_graphql() {
    let server = MockServer::start().await;
    live_state(&server).await;
    let api = scm(&server);
    let draft = {
        Mock::given(method("GET"))
            .and(path("/repos/acme/api/pulls/7"))
            .respond_with(ResponseTemplate::new(200).set_body_json(pull(7, BRANCH, "feat: x", true)))
            .up_to_n_times(2)
            .mount(&server)
            .await;
        api.get_pull_request(&repo(), 7).await.unwrap()
    };

    let err = api
        .mark_ready(&draft, &Approval::policy("autonomous"))
        .await
        .unwrap_err();
    assert!(matches!(err, RoninError::PolicyDenied(_)), "{err}");

    Mock::given(method("POST"))
        .and(path("/graphql"))
        .and(header("authorization", format!("Bearer {TOKEN}").as_str()))
        .and(body_partial_json(json!({ "variables": { "id": "PR_node7" } })))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "data": { "markPullRequestReadyForReview": { "pullRequest": { "isDraft": false } } }
        })))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/repos/acme/api/pulls/7"))
        .respond_with(ResponseTemplate::new(200).set_body_json(pull(7, BRANCH, "feat: x", false)))
        .mount(&server)
        .await;

    let ready = api.mark_ready(&draft, &Approval::human("alice", None)).await.unwrap();
    assert_eq!(ready.state, PrState::Open);
    // Already ready: no second mutation (the GraphQL mock expects exactly one call).
    assert_eq!(
        api.mark_ready(&ready, &Approval::human("alice", None))
            .await
            .unwrap()
            .state,
        PrState::Open
    );
}

#[tokio::test]
async fn graphql_errors_surface() {
    let server = MockServer::start().await;
    live_state(&server).await;
    Mock::given(method("GET"))
        .and(path("/repos/acme/api/pulls/7"))
        .respond_with(ResponseTemplate::new(200).set_body_json(pull(7, BRANCH, "feat: x", true)))
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/graphql"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "errors": [{ "message": "Resource not accessible by integration" }]
        })))
        .mount(&server)
        .await;
    let api = scm(&server);
    let pr = api.get_pull_request(&repo(), 7).await.unwrap();
    let err = api.mark_ready(&pr, &Approval::human("alice", None)).await.unwrap_err();
    assert!(
        err.to_string().contains("Resource not accessible by integration"),
        "{err}"
    );
}

#[tokio::test]
async fn missing_prs_are_not_found_and_tokens_stay_out_of_errors() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/repos/acme/api/pulls/404"))
        .respond_with(ResponseTemplate::new(404).set_body_json(json!({ "message": "Not Found" })))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/repos/acme/api/pulls/401"))
        .respond_with(
            ResponseTemplate::new(401).set_body_json(json!({ "message": format!("Bad credentials: {TOKEN}") })),
        )
        .mount(&server)
        .await;
    let api = scm(&server);
    assert!(matches!(
        api.get_pull_request(&repo(), 404).await,
        Err(RoninError::NotFound { .. })
    ));
    let err = api.get_pull_request(&repo(), 401).await.unwrap_err().to_string();
    assert!(err.contains("401") && !err.contains(TOKEN), "{err}");

    let gitlab = RepoRef::new(ScmKind::GitLab, "acme", "api");
    assert!(matches!(
        api.get_pull_request(&gitlab, 1).await,
        Err(RoninError::InvalidInput(_))
    ));
}

#[tokio::test]
async fn waits_out_an_exhausted_rate_limit() {
    let server = MockServer::start().await;
    live_state(&server).await;
    let reset = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs()
        + 1;
    Mock::given(method("GET"))
        .and(path("/repos/acme/api/pulls/7"))
        .respond_with(
            ResponseTemplate::new(403)
                .insert_header("x-ratelimit-remaining", "0")
                .insert_header("x-ratelimit-reset", reset.to_string().as_str())
                .set_body_json(json!({ "message": "API rate limit exceeded" })),
        )
        .up_to_n_times(1)
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/repos/acme/api/pulls/7"))
        .respond_with(ResponseTemplate::new(200).set_body_json(pull(7, BRANCH, "feat: x", true)))
        .mount(&server)
        .await;
    assert_eq!(scm(&server).get_pull_request(&repo(), 7).await.unwrap().number, 7);
}

#[tokio::test]
async fn pull_request_diffs_are_rebuilt_from_the_files_api() {
    let server = MockServer::start().await;
    let page = |n: usize, start: usize| -> Value {
        (start..start + n)
            .map(|i| json!({ "filename": format!("src/f{i}.rs"), "status": "modified", "patch": format!("@@ -1 +1 @@\n-old{i}\n+new{i}") }))
            .collect::<Vec<_>>()
            .into()
    };
    Mock::given(method("GET"))
        .and(path("/repos/acme/api/pulls/17/files"))
        .and(query_param("page", "1"))
        .and(header("authorization", format!("Bearer {TOKEN}").as_str()))
        .respond_with(ResponseTemplate::new(200).set_body_json(page(100, 0)))
        .mount(&server)
        .await;
    let mut second = page(1, 100);
    second.as_array_mut().unwrap().extend([
        json!({ "filename": "docs/new.md", "status": "added", "patch": "@@ -0,0 +1 @@\n+hello" }),
        json!({ "filename": "src/new_name.rs", "previous_filename": "src/old_name.rs", "status": "renamed" }),
        json!({ "filename": "logo.png", "status": "removed" }),
    ]);
    Mock::given(method("GET"))
        .and(path("/repos/acme/api/pulls/17/files"))
        .and(query_param("page", "2"))
        .respond_with(ResponseTemplate::new(200).set_body_json(second))
        .mount(&server)
        .await;

    let diff = scm(&server).pull_request_diff(&repo(), 17).await.unwrap();
    assert_eq!(diff.matches("diff --git").count(), 104);
    assert!(
        diff.contains(
            "diff --git a/src/f0.rs b/src/f0.rs\n--- a/src/f0.rs\n+++ b/src/f0.rs\n@@ -1 +1 @@\n-old0\n+new0\n"
        )
    );
    assert!(diff.contains("--- /dev/null\n+++ b/docs/new.md\n@@ -0,0 +1 @@\n+hello\n"));
    assert!(diff.contains("diff --git a/src/old_name.rs b/src/new_name.rs"));
    assert!(diff.contains("+++ /dev/null\n(removed without an inline patch)"));

    Mock::given(method("GET"))
        .and(path("/repos/acme/api/pulls/99/files"))
        .respond_with(ResponseTemplate::new(404).set_body_json(json!({ "message": "Not Found" })))
        .mount(&server)
        .await;
    let missing = scm(&server).pull_request_diff(&repo(), 99).await;
    assert!(matches!(missing, Err(RoninError::NotFound { .. })), "{missing:?}");
}
