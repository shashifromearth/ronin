//! The API over the real router, scheduler and send gate, with mock providers.

use std::sync::Arc;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use http_body_util::BodyExt;
use ronin_api::{ApiConfig, ApiState, router};
use ronin_core::context::Services;
use ronin_core::draft::{ChannelKind, Draft, DraftStatus, DraftTarget};
use ronin_core::mock::{MockKit, sample_task};
use ronin_core::secret::Secret;
use ronin_core::traits::store::{AuditLog, DraftStore, TaskStore};
use ronin_scheduler::{Scheduler, SchedulerConfig};
use serde_json::{Value, json};
use tower::ServiceExt;

const TOKEN: &str = "test-token-0123456789";

struct Harness {
    kit: MockKit,
    app: axum::Router,
}

fn harness(token: Option<&str>) -> Harness {
    let kit = MockKit::new();
    let services: Arc<Services> = Arc::new(kit.services());
    let scheduler = Arc::new(Scheduler::new(
        services,
        Arc::new(ronin_modes::mode_for),
        SchedulerConfig::default(),
    ));
    let config = ApiConfig {
        token: token.map(Secret::new),
        ..ApiConfig::default()
    };
    Harness {
        kit,
        app: router(ApiState::new(scheduler, config, true)),
    }
}

impl Harness {
    async fn call(&self, method: &str, uri: &str, body: Option<Value>, token: Option<&str>) -> (StatusCode, Value) {
        self.call_host(method, uri, body, token, "127.0.0.1:7878").await
    }

    async fn call_host(
        &self,
        method: &str,
        uri: &str,
        body: Option<Value>,
        token: Option<&str>,
        host: &str,
    ) -> (StatusCode, Value) {
        let mut request = Request::builder().method(method).uri(uri).header("host", host);
        if let Some(token) = token {
            request = request.header("authorization", format!("Bearer {token}"));
        }
        let request = match body {
            Some(body) => request
                .header("content-type", "application/json")
                .body(Body::from(body.to_string())),
            None => request.body(Body::empty()),
        }
        .unwrap();
        let response = self.app.clone().oneshot(request).await.unwrap();
        let status = response.status();
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        let value = if bytes.is_empty() {
            Value::Null
        } else {
            serde_json::from_slice(&bytes).unwrap_or_else(|_| Value::String(String::from_utf8_lossy(&bytes).into()))
        };
        (status, value)
    }

    async fn pending_draft(&self) -> Draft {
        let draft = Draft::new(
            DraftTarget::new(ChannelKind::Slack, "#eng"),
            Some("PROJ-42".into()),
            "All green",
        );
        self.kit.store.put_draft(&draft).await.unwrap();
        draft
    }
}

#[tokio::test]
async fn reads_are_open_on_loopback_and_the_dashboard_is_served() {
    let h = harness(Some(TOKEN));
    let (status, body) = h.call("GET", "/healthz", None, None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["ok"], true);
    let (status, body) = h.call("GET", "/api/status", None, None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["send_policy"], "draft_only");
    let (status, body) = h.call("GET", "/", None, None).await;
    assert_eq!(status, StatusCode::OK);
    assert!(body.as_str().unwrap().contains("<title>Ronin</title>"));
}

#[tokio::test]
async fn foreign_host_headers_are_refused() {
    let h = harness(Some(TOKEN));
    let (status, _) = h.call_host("GET", "/api/runs", None, None, "evil.example:7878").await;
    assert_eq!(status, StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn mutations_need_the_token() {
    let h = harness(Some(TOKEN));
    let draft = h.pending_draft().await;
    let uri = format!("/api/drafts/{}/approve", draft.id);
    let (status, _) = h.call("POST", &uri, Some(json!({ "by": "alice" })), None).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    let (status, _) = h
        .call(
            "POST",
            &uri,
            Some(json!({ "by": "alice" })),
            Some("wrong-token-0123456789"),
        )
        .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert_eq!(
        h.kit.store.get_draft(draft.id).await.unwrap().status,
        DraftStatus::Pending
    );

    // Without a configured token the API is read-only.
    let ro = harness(None);
    let draft = ro.pending_draft().await;
    let (status, body) = ro
        .call(
            "POST",
            &format!("/api/drafts/{}/approve", draft.id),
            Some(json!({ "by": "alice" })),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert!(body["error"].as_str().unwrap().contains("read-only"));
}

#[tokio::test]
async fn approve_and_send_goes_through_the_gate_and_the_audit_log() {
    let h = harness(Some(TOKEN));
    let draft = h.pending_draft().await;

    // Sending before approval is refused by the gate.
    let (status, body) = h
        .call(
            "POST",
            &format!("/api/drafts/{}/send", draft.id),
            Some(json!({ "by": "alice" })),
            Some(TOKEN),
        )
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");

    let (status, body) = h
        .call(
            "POST",
            &format!("/api/drafts/{}/approve", draft.id),
            Some(json!({ "by": "alice", "note": "lgtm", "send": true })),
            Some(TOKEN),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["status"], "sent");
    assert_eq!(h.kit.slack.sent().len(), 1);

    let (status, body) = h.call("GET", "/api/audit/verify", None, None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["ok"], true, "{body}");
    let actions: Vec<String> = h
        .kit
        .store
        .list_audit(0, 100)
        .await
        .unwrap()
        .iter()
        .map(|e| e.entry.action.to_string())
        .collect();
    assert!(
        actions.iter().any(|a| a == "draft_approved") && actions.iter().any(|a| a == "draft_sent"),
        "{actions:?}"
    );
}

#[tokio::test]
async fn reject_needs_a_name_and_records_it() {
    let h = harness(Some(TOKEN));
    let draft = h.pending_draft().await;
    let uri = format!("/api/drafts/{}/reject", draft.id);
    let (status, _) = h.call("POST", &uri, Some(json!({ "by": "  " })), Some(TOKEN)).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let (status, body) = h
        .call(
            "POST",
            &uri,
            Some(json!({ "by": "bob", "note": "wrong channel" })),
            Some(TOKEN),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["status"], "rejected");
}

#[tokio::test]
async fn runs_are_queued_from_stored_tasks_and_listed_newest_first() {
    let h = harness(Some(TOKEN));
    h.kit
        .store
        .upsert_task(&sample_task("PROJ-42", "Add login rate limit"))
        .await
        .unwrap();

    let (status, body) = h
        .call(
            "POST",
            "/api/runs",
            Some(json!({ "task": "PROJ-42", "mode": "status_reporter", "dry_run": true })),
            Some(TOKEN),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    assert_eq!(body["state"], "queued");
    let id = body["id"].as_str().unwrap().to_string();

    let (status, body) = h
        .call(
            "POST",
            "/api/runs",
            Some(json!({ "task": "PROJ-42", "mode": "wizardry" })),
            Some(TOKEN),
        )
        .await;
    assert!(status.is_client_error(), "unknown modes are refused: {status} {body}");
    let (status, body) = h
        .call(
            "POST",
            "/api/runs",
            Some(json!({ "task": "PROJ-42", "mode": "triage", "dry_run": true })),
            Some(TOKEN),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "every mode is built: {body}");

    let (_, runs) = h.call("GET", "/api/runs?state=queued", None, None).await;
    assert_eq!(runs.as_array().unwrap().len(), 2);
    let (status, detail) = h.call("GET", &format!("/api/runs/{id}"), None, None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(detail["run"]["task_key"], "PROJ-42");

    let (status, body) = h
        .call("POST", &format!("/api/runs/{id}/cancel"), Some(json!({})), Some(TOKEN))
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["state"], "cancelled");

    let (status, _) = h.call("GET", "/api/runs/run_not-an-id", None, None).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn history_and_timeline_show_how_a_task_went() {
    use ronin_core::artifact::{Artifact, ArtifactContent, ArtifactKind};
    use ronin_core::audit::{Actor, AuditAction, AuditEntry};
    use ronin_core::budget::Budget;
    use ronin_core::mode::ModeKind;
    use ronin_core::run::{Run, RunState};
    use ronin_core::traits::store::{ArtifactStore, RunStore};

    let h = harness(None);
    let mut task = sample_task("PROJ-42", "Add login rate limit");
    task.id = h.kit.store.upsert_task(&task).await.unwrap();
    h.kit
        .store
        .upsert_task(&sample_task("PROJ-43", "Never ran"))
        .await
        .unwrap();
    let mut run = Run::new(&task, ModeKind::Development, Budget::default()).with_ask("Use 5 per minute");
    for state in [
        RunState::Preparing,
        RunState::Planning,
        RunState::Executing,
        RunState::Verifying,
        RunState::Packaging,
        RunState::Reporting,
        RunState::Completed,
    ] {
        run.transition(state, None).unwrap();
    }
    h.kit.store.insert_run(&run).await.unwrap();
    let report = Artifact::new(
        run.id,
        task.id,
        ArtifactKind::TestReport,
        "verification.txt",
        ArtifactContent::Text {
            body: "`unit · cargo test` — pass, 3 passed".into(),
        },
    );
    h.kit.store.put_artifact(&report).await.unwrap();
    for (action, subject, details) in [
        (
            AuditAction::CommandRun,
            "cargo test",
            json!({ "exit_code": 0, "duration_ms": 1200 }),
        ),
        (
            AuditAction::PrOpened,
            "https://github.com/acme/api/pull/3",
            json!({ "number": 3, "state": "draft" }),
        ),
    ] {
        let entry = AuditEntry::new(Actor::Ronin { run_id: Some(run.id) }, action, subject)
            .with_run(run.id)
            .with_task(task.id)
            .with_details(details);
        h.kit.store.append(entry).await.unwrap();
    }

    let (status, rows) = h.call("GET", "/api/history", None, None).await;
    assert_eq!(status, StatusCode::OK, "{rows}");
    let rows = rows.as_array().unwrap();
    assert_eq!(rows.len(), 1, "tasks Ronin never ran are left out by default");
    assert_eq!(rows[0]["task"]["key"], "PROJ-42");
    assert_eq!(rows[0]["outcome"], "pr_open");
    assert_eq!(rows[0]["pr"]["number"], 3);
    let (_, all) = h.call("GET", "/api/history?include_idle=true", None, None).await;
    assert_eq!(all.as_array().unwrap().len(), 2);
    let (_, merged) = h.call("GET", "/api/history?outcome=merged", None, None).await;
    assert!(merged.as_array().unwrap().is_empty());
    let (_, found) = h
        .call("GET", "/api/history?q=rate%20LIMIT&mode=development", None, None)
        .await;
    assert_eq!(found.as_array().unwrap().len(), 1);
    let (status, _) = h.call("GET", "/api/history?outcome=sideways", None, None).await;
    assert!(status.is_client_error());
    let (status, _) = h.call("GET", "/api/history?since=yesterday", None, None).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);

    let (status, t) = h.call("GET", "/api/tasks/proj-42/timeline", None, None).await;
    assert_eq!(status, StatusCode::OK, "{t}");
    assert_eq!(t["outcome"], "pr_open");
    assert_eq!(t["runs"][0]["ask"], "Use 5 per minute");
    let titles: Vec<&str> = t["events"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| e["title"].as_str().unwrap())
        .collect();
    for wanted in [
        "Queued a development run",
        "Ran `cargo test`",
        "Recorded the verification results",
        "Opened draft PR #3",
        "Run completed",
    ] {
        assert!(titles.contains(&wanted), "missing {wanted:?} in {titles:?}");
    }
    let link = t["events"]
        .as_array()
        .unwrap()
        .iter()
        .find(|e| e["detail"] == "verification.txt")
        .and_then(|e| e["link"].as_str())
        .unwrap()
        .to_string();
    let (status, artifact) = h
        .call("GET", &format!("/api/tasks/PROJ-42/artifacts/{link}"), None, None)
        .await;
    assert_eq!(status, StatusCode::OK, "{artifact}");
    assert_eq!(artifact["content"]["body"], "`unit · cargo test` — pass, 3 passed");
    // Another task's artifacts are not reachable through this one.
    let (status, _) = h
        .call("GET", &format!("/api/tasks/PROJ-43/artifacts/{link}"), None, None)
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let (status, _) = h.call("GET", "/api/tasks/NOPE-1/timeline", None, None).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}
