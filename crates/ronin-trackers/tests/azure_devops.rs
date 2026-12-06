//! `AzureDevOpsTracker` against a mock Azure DevOps (wiremock): WIQL building, batched fetches,
//! the work item → `Task` mapping, ids, not-found, auth and redaction.

use ronin_core::RoninError;
use ronin_core::repo::ScmKind;
use ronin_core::secret::Secret;
use ronin_core::task::{Priority, TaskKind, TaskLinkKind, TaskQuery, TaskStatus};
use ronin_core::traits::tracker::IssueTracker;
use ronin_trackers::http::base64;
use ronin_trackers::{AzureDevOpsConfig, AzureDevOpsTracker, HttpConfig};
use serde_json::{Value, json};
use wiremock::matchers::{body_partial_json, header, method, path, query_param};
use wiremock::{Mock, MockServer, Request, ResponseTemplate};

const PAT: &str = "ado-pat-secret-value-0123456789";
const WIQL_PATH: &str = "/acme/Fabrikam%20Fiber/_apis/wit/wiql";
const BATCH_PATH: &str = "/acme/_apis/wit/workitemsbatch";

fn fast_http() -> HttpConfig {
    HttpConfig {
        timeout_secs: 5,
        max_retries: 1,
        max_retry_wait_secs: 5,
        backoff_ms: 1,
    }
}

fn config(server: &MockServer) -> AzureDevOpsConfig {
    let mut config = AzureDevOpsConfig {
        org_url: format!("{}/acme", server.uri()),
        project: "Fabrikam Fiber".into(),
        page_size: 2,
        http: fast_http(),
        ..Default::default()
    };
    config
        .repos
        .components
        .insert("Fabrikam Fiber\\Billing".into(), "gitlab:acme/billing".into());
    config.repos.default = Some("acme/fallback".into());
    config
}

fn tracker(server: &MockServer) -> AzureDevOpsTracker {
    AzureDevOpsTracker::new(config(server), Secret::new(PAT)).unwrap()
}

fn basic_auth() -> String {
    format!("Basic {}", base64(format!(":{PAT}").as_bytes()))
}

fn work_item(id: u64, kind: &str, state: &str) -> Value {
    json!({
        "id": id,
        "rev": 3,
        "fields": {
            "System.TeamProject": "Fabrikam Fiber",
            "System.AreaPath": "Fabrikam Fiber",
            "System.WorkItemType": kind,
            "System.State": state,
            "System.Title": format!("Item {id}"),
            "System.CreatedDate": "2026-11-01T09:00:00.123Z",
            "System.ChangedDate": "2026-12-01T10:30:00Z",
        },
        "url": format!("https://dev.azure.com/acme/_apis/wit/workItems/{id}"),
    })
}

fn rich_story() -> Value {
    let mut item = work_item(4711, "User Story", "Active");
    let fields = item["fields"].as_object_mut().unwrap();
    fields.insert("Microsoft.VSTS.Common.Priority".into(), json!(2));
    fields.insert("System.Tags".into(), json!("backend; repo:github:acme/api"));
    fields.insert(
        "System.AssignedTo".into(),
        json!({ "displayName": "Alice Example", "uniqueName": "alice@example.com", "id": "a1" }),
    );
    fields.insert(
        "System.CreatedBy".into(),
        json!({ "displayName": "Bob Example", "uniqueName": "bob@example.com" }),
    );
    fields.insert(
        "System.Description".into(),
        json!("<div>Login can be <b>brute-forced</b> &amp; must be rate limited.</div><div><br></div><div>See <a href=\"https://wiki.example.com/auth\">design</a>.</div>"),
    );
    fields.insert(
        "Microsoft.VSTS.Common.AcceptanceCriteria".into(),
        json!("<ul><li>Returns 429 after 5 failed attempts</li><li>Logs the client&#39;s IP</li></ul>"),
    );
    item["relations"] = json!([
        { "rel": "System.LinkTypes.Hierarchy-Reverse", "url": "https://dev.azure.com/acme/_apis/wit/workItems/4700", "attributes": { "name": "Parent" } },
        { "rel": "Hyperlink", "url": "https://github.com/acme/api/pull/17", "attributes": { "comment": "PR #17" } },
        { "rel": "ArtifactLink", "url": "vstfs:///Git/PullRequestId/p1%2Fr1%2F42", "attributes": { "name": "Pull Request" } },
    ]);
    item["_links"] = json!({ "html": { "href": "https://dev.azure.com/acme/Fabrikam%20Fiber/_workitems/edit/4711" } });
    item
}

fn billing_bug() -> Value {
    let mut item = work_item(4712, "Bug", "New");
    let fields = item["fields"].as_object_mut().unwrap();
    fields.insert("Microsoft.VSTS.Common.Priority".into(), json!(1));
    fields.insert("System.AreaPath".into(), json!("Fabrikam Fiber\\Billing\\API"));
    fields.insert(
        "Microsoft.VSTS.TCM.ReproSteps".into(),
        json!("<p>Invoices double-charge.</p><h3>Acceptance Criteria</h3><ol><li>One charge per invoice</li><li>Refund issued</li></ol>"),
    );
    fields.insert(
        "Microsoft.VSTS.Common.AcceptanceCriteria".into(),
        json!("<div><br></div>"),
    );
    item
}

fn ids(list: &[u64]) -> Value {
    json!({ "queryType": "flat", "workItems": list.iter().map(|id| json!({ "id": id, "url": "x" })).collect::<Vec<_>>() })
}

async fn requests(server: &MockServer) -> Vec<Request> {
    server.received_requests().await.unwrap_or_default()
}

fn body(request: &Request) -> Value {
    serde_json::from_slice(&request.body).unwrap()
}

#[tokio::test]
async fn pull_builds_wiql_batches_and_maps() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path(WIQL_PATH))
        .and(query_param("$top", "1000"))
        .and(query_param("timePrecision", "true"))
        .and(query_param("api-version", "7.1"))
        .and(header("authorization", basic_auth().as_str()))
        .respond_with(ResponseTemplate::new(200).set_body_json(ids(&[4711, 4712, 4713])))
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path(BATCH_PATH))
        .and(body_partial_json(json!({ "ids": [4713] })))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(json!({ "count": 1, "value": [work_item(4713, "Task", "Closed")] })),
        )
        .with_priority(1)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path(BATCH_PATH))
        .and(query_param("api-version", "7.1"))
        .and(body_partial_json(json!({ "ids": [4711, 4712], "$expand": "All" })))
        // Out of order on purpose: WIQL's order must win.
        .respond_with(
            ResponseTemplate::new(200).set_body_json(json!({ "count": 2, "value": [billing_bug(), rich_story()] })),
        )
        .mount(&server)
        .await;

    let since = chrono::DateTime::parse_from_rfc3339("2026-11-30T00:00:00Z")
        .unwrap()
        .with_timezone(&chrono::Utc);
    let query = TaskQuery {
        assignee: Some("me".into()),
        labels: vec!["backend".into()],
        statuses: vec![TaskStatus::Todo, TaskStatus::InProgress],
        updated_since: Some(since),
        ..Default::default()
    };
    let tasks = tracker(&server).pull(&query).await.unwrap();
    assert_eq!(
        tasks.iter().map(|t| t.key()).collect::<Vec<_>>(),
        ["4711", "4712"],
        "4713 is closed"
    );

    let sent = requests(&server).await;
    assert_eq!(sent.len(), 3, "one WIQL query and two batches of at most page_size");
    assert_eq!(
        body(&sent[0])["query"],
        "SELECT [System.Id] FROM WorkItems WHERE [System.TeamProject] = 'Fabrikam Fiber' \
         AND [System.AssignedTo] = @Me AND [System.Tags] CONTAINS 'backend' \
         AND [System.State] NOT IN ('Proposed', 'Resolved', 'Done', 'Closed', 'Removed') \
         AND [System.ChangedDate] >= '2026-11-30T00:00:00Z' ORDER BY [System.ChangedDate] DESC"
    );
    assert_eq!(body(&sent[1])["errorPolicy"], "Omit");

    let story = &tasks[0];
    assert_eq!(story.title, "Item 4711");
    assert_eq!(
        (story.kind, story.status, story.raw_status.as_str()),
        (TaskKind::Story, TaskStatus::InProgress, "Active")
    );
    assert_eq!(story.priority, Priority::High);
    assert_eq!(story.labels, ["backend", "repo:github:acme/api"]);
    assert_eq!(story.assignee.as_deref(), Some("Alice Example"));
    assert_eq!(story.reporter.as_deref(), Some("Bob Example"));
    assert_eq!(
        story.description,
        "Login can be brute-forced & must be rate limited.\n\nSee design (https://wiki.example.com/auth)."
    );
    assert_eq!(
        story.acceptance_criteria,
        ["Returns 429 after 5 failed attempts", "Logs the client's IP"],
        "the dedicated field wins"
    );
    assert_eq!(
        story.external.url.as_deref(),
        Some("https://dev.azure.com/acme/Fabrikam%20Fiber/_workitems/edit/4711")
    );
    let repo = story.repo.as_ref().unwrap();
    assert_eq!(
        (repo.provider, repo.slug().as_str()),
        (ScmKind::GitHub, "acme/api"),
        "tag beats area path"
    );
    assert_eq!(story.created_at.to_rfc3339(), "2026-11-01T09:00:00.123+00:00");
    assert_eq!(story.updated_at.to_rfc3339(), "2026-12-01T10:30:00+00:00");
    let parent = &story.links[0];
    assert_eq!(
        (parent.kind, parent.title.as_deref()),
        (TaskLinkKind::Issue, Some("parent #4700"))
    );
    assert_eq!(
        parent.url,
        format!("{}/acme/Fabrikam%20Fiber/_workitems/edit/4700", server.uri())
    );
    assert_eq!(
        story
            .links
            .iter()
            .filter(|l| l.kind == TaskLinkKind::PullRequest)
            .count(),
        2
    );
    assert_eq!(story.raw["fields"]["System.State"], "Active");

    let bug = &tasks[1];
    assert_eq!(
        (bug.kind, bug.status, bug.priority),
        (TaskKind::Bug, TaskStatus::Todo, Priority::Highest)
    );
    assert!(
        bug.description.starts_with("Invoices double-charge."),
        "repro steps stand in for the description"
    );
    assert_eq!(
        bug.acceptance_criteria,
        ["One charge per invoice", "Refund issued"],
        "an empty field falls back to the description"
    );
    let repo = bug.repo.as_ref().unwrap();
    assert_eq!(
        (repo.provider, repo.slug().as_str()),
        (ScmKind::GitLab, "acme/billing"),
        "the closest mapped area path"
    );
    assert_eq!(
        bug.external.url.as_deref(),
        Some(format!("{}/acme/Fabrikam%20Fiber/_workitems/edit/4712", server.uri()).as_str()),
        "built when _links is absent"
    );
}

#[tokio::test]
async fn unfiltered_pulls_ask_wiql_only_for_the_limit() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path(WIQL_PATH))
        .and(query_param("$top", "1"))
        .respond_with(ResponseTemplate::new(200).set_body_json(ids(&[7])))
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path(BATCH_PATH))
        .and(body_partial_json(json!({ "ids": [7] })))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(json!({ "value": [work_item(7, "Product Backlog Item", "Committed")] })),
        )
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
        (tasks[0].kind, tasks[0].status),
        (TaskKind::Story, TaskStatus::InProgress)
    );
    assert_eq!(
        tasks[0].repo.as_ref().unwrap().slug(),
        "acme/fallback",
        "no tag or area mapping: the default"
    );
    assert_eq!(
        body(&requests(&server).await[0])["query"],
        "SELECT [System.Id] FROM WorkItems WHERE [System.TeamProject] = 'Fabrikam Fiber' ORDER BY [System.ChangedDate] DESC"
    );
}

#[tokio::test]
async fn raw_wiql_is_sent_verbatim_and_link_queries_work() {
    let server = MockServer::start().await;
    let raw = "SELECT [System.Id] FROM WorkItemLinks WHERE [Source].[System.Id] = 1 MODE (MustContain)";
    Mock::given(method("POST"))
        .and(path(WIQL_PATH))
        .and(body_partial_json(json!({ "query": raw })))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "queryType": "oneHop",
            "workItemRelations": [
                { "rel": null, "source": null, "target": { "id": 1 } },
                { "rel": "System.LinkTypes.Hierarchy-Forward", "source": { "id": 1 }, "target": { "id": 2 } },
            ],
        })))
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path(BATCH_PATH))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "value": [work_item(1, "Epic", "Removed"), work_item(2, "Feature", "Done")]
        })))
        .mount(&server)
        .await;
    let tasks = tracker(&server)
        .pull(&TaskQuery {
            raw: Some(raw.into()),
            statuses: vec![TaskStatus::Todo],
            ..Default::default()
        })
        .await
        .unwrap();
    let got: Vec<_> = tasks.iter().map(|t| (t.key(), t.kind, t.status)).collect();
    assert_eq!(
        got,
        [
            ("1", TaskKind::Epic, TaskStatus::Cancelled),
            ("2", TaskKind::Epic, TaskStatus::Done)
        ],
        "raw WIQL is not post-filtered"
    );
}

#[tokio::test]
async fn get_accepts_id_forms_and_maps_404() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/acme/_apis/wit/workitems/4711"))
        .and(query_param("$expand", "All"))
        .and(query_param("api-version", "7.1"))
        .and(header("authorization", basic_auth().as_str()))
        .respond_with(ResponseTemplate::new(200).set_body_json(rich_story()))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/acme/_apis/wit/workitems/404"))
        .respond_with(ResponseTemplate::new(404).set_body_json(json!({
            "message": "TF401232: Work item 404 does not exist, or you do not have permissions to read it.",
            "typeKey": "WorkItemUnauthorizedAccessException",
        })))
        .mount(&server)
        .await;

    let ado = tracker(&server);
    for key in ["4711", "#4711", " AB#4711 "] {
        let task = ado.get(key).await.unwrap();
        assert_eq!(task.key(), "4711", "{key}");
        assert_eq!(task.acceptance_criteria.len(), 2);
    }
    assert!(matches!(
        ado.get("404").await,
        Err(RoninError::NotFound { entity: "task", ref id }) if id == "404"
    ));

    let before = requests(&server).await.len();
    for bad in ["PROJ-1", "../1", "", "0"] {
        assert!(matches!(ado.get(bad).await, Err(RoninError::InvalidInput(_))), "{bad}");
    }
    assert_eq!(
        requests(&server).await.len(),
        before,
        "invalid ids never reach the network"
    );
}

#[tokio::test]
async fn health_checks_the_project_and_never_echoes_the_pat() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/acme/_apis/projects/Fabrikam%20Fiber"))
        .and(query_param("api-version", "7.1"))
        .and(header("authorization", basic_auth().as_str()))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({ "id": "p1", "name": "Fabrikam Fiber" })))
        .mount(&server)
        .await;
    tracker(&server).health().await.unwrap();

    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/acme/_apis/projects/Fabrikam%20Fiber"))
        .respond_with(ResponseTemplate::new(401).set_body_json(json!({ "message": format!("PAT {PAT} has expired") })))
        .mount(&server)
        .await;
    let error = tracker(&server).health().await.unwrap_err();
    let message = error.to_string();
    assert!(!message.contains(PAT), "{message}");
    assert!(message.contains("401") && message.contains("[REDACTED]"), "{message}");
    assert!(!error.is_retryable());

    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .respond_with(ResponseTemplate::new(404))
        .mount(&server)
        .await;
    assert!(matches!(
        tracker(&server).health().await,
        Err(RoninError::NotFound { entity: "project", .. })
    ));
}

/// Hands out `eyJ.token.N`, counting calls, or fails when told to.
struct Rotating {
    calls: std::sync::atomic::AtomicUsize,
    fail: bool,
}

#[async_trait::async_trait]
impl ronin_trackers::http::TokenSource for Rotating {
    async fn token(&self) -> ronin_core::Result<Secret> {
        if self.fail {
            return Err(RoninError::Config("azure devops: not signed in; run `az login`".into()));
        }
        let n = self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1;
        Ok(Secret::new(format!("eyJhbGciOiJSUzI1NiJ9.token.{n}")))
    }
}

#[tokio::test]
async fn a_token_source_signs_every_request_with_a_fresh_bearer_token() {
    let server = MockServer::start().await;
    for n in 1..=2 {
        Mock::given(method("GET"))
            .and(path("/acme/_apis/projects/Fabrikam%20Fiber"))
            .and(header(
                "authorization",
                format!("Bearer eyJhbGciOiJSUzI1NiJ9.token.{n}").as_str(),
            ))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({ "id": "p1" })))
            .expect(1)
            .mount(&server)
            .await;
    }
    let source = std::sync::Arc::new(Rotating {
        calls: 0.into(),
        fail: false,
    });
    let ado = AzureDevOpsTracker::with_token_source(config(&server), source.clone()).unwrap();
    ado.health().await.unwrap();
    ado.health().await.unwrap();
    assert_eq!(source.calls.load(std::sync::atomic::Ordering::SeqCst), 2);

    let failing = std::sync::Arc::new(Rotating {
        calls: 0.into(),
        fail: true,
    });
    let before = requests(&server).await.len();
    let ado = AzureDevOpsTracker::with_token_source(config(&server), failing).unwrap();
    let message = ado.health().await.unwrap_err().to_string();
    assert!(message.contains("az login"), "{message}");
    assert_eq!(requests(&server).await.len(), before, "no request without a token");
}
