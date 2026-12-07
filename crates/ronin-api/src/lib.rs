//! Ronin's HTTP API and web dashboard.
//!
//! Everything a human does with Ronin from a browser or a script: list runs and drafts, queue a
//! run, cancel or requeue one, approve, reject and send drafts, read and verify the audit log,
//! browse every task Ronin worked on and open one task's timeline.
//! The API goes through the same `Services` and `Scheduler` as the CLI, so the send gate, the
//! audit chain and redaction apply unchanged: an approval here is the same `Approval` the CLI
//! records, and a draft still leaves only through `Services::send_draft`.
//!
//! Safety defaults:
//! * Binds to `127.0.0.1`. Binding anything else requires a token, which then guards reads too.
//! * Every mutation needs `Authorization: Bearer <token>` (`RONIN_API_TOKEN`). Without a
//!   configured token the API is read-only.
//! * On loopback, requests whose `Host` is not a loopback name are refused (DNS rebinding).
//! * Errors are scrubbed with the services' redactor before they leave the process.

use std::net::SocketAddr;
use std::sync::Arc;

use axum::extract::{Path, Query, Request, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::middleware::{self, Next};
use axum::response::sse::{Event, KeepAlive, Sse};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use chrono::{DateTime, Utc};
use futures_util::Stream;
use ronin_core::artifact::Artifact;
use ronin_core::audit::Actor;
use ronin_core::budget::{Budget, Usd};
use ronin_core::draft::{Draft, DraftStatus, DraftTarget};
use ronin_core::ids::{ArtifactId, DraftId, RunId};
use ronin_core::mode::ModeKind;
use ronin_core::policy::Approval;
use ronin_core::run::{Run, RunState};
use ronin_core::secret::Secret;
use ronin_core::task::TrackerKind;
use ronin_core::timeline::{self, HistoryQuery, Outcome, TaskHistory, TaskTimeline};
use ronin_core::traits::store::{ArtifactFilter, DraftFilter, RunFilter, TaskFilter};
use ronin_core::{Result, RoninError};
use ronin_scheduler::{RunRequest, Scheduler, resolve_task};
use serde::Deserialize;
use serde_json::{Value, json};
use std::convert::Infallible;
use tokio::sync::broadcast::error::RecvError;

const DASHBOARD_HTML: &str = include_str!("dashboard/index.html");
const DASHBOARD_JS: &str = include_str!("dashboard/app.js");
const DASHBOARD_CSS: &str = include_str!("dashboard/app.css");

#[derive(Debug, Clone)]
pub struct ApiConfig {
    /// Guards every mutation (and, off loopback, every read). `None`: read-only API.
    pub token: Option<Secret>,
    /// For runs queued without an explicit budget.
    pub default_budget: Budget,
    /// For `POST /api/runs` bodies that name no tracker.
    pub default_tracker: TrackerKind,
}

impl Default for ApiConfig {
    fn default() -> Self {
        Self {
            token: None,
            default_budget: Budget::default(),
            default_tracker: TrackerKind::Jira,
        }
    }
}

struct Inner {
    scheduler: Arc<Scheduler>,
    config: ApiConfig,
    /// Bound to loopback: reads are open, `Host` must be a loopback name.
    loopback: bool,
    /// Turns `true` when the server is shutting down: open event streams end, so the graceful
    /// shutdown is not left waiting on them.
    closing: tokio::sync::watch::Sender<bool>,
}

#[derive(Clone)]
pub struct ApiState(Arc<Inner>);

impl ApiState {
    pub fn new(scheduler: Arc<Scheduler>, config: ApiConfig, loopback: bool) -> Self {
        Self(Arc::new(Inner {
            scheduler,
            config,
            loopback,
            closing: tokio::sync::watch::Sender::new(false),
        }))
    }

    fn scheduler(&self) -> &Scheduler {
        &self.0.scheduler
    }

    fn err(&self, e: RoninError) -> ApiError {
        let status = match &e {
            RoninError::NotFound { .. } => StatusCode::NOT_FOUND,
            RoninError::InvalidInput(_) | RoninError::InvalidTransition { .. } => StatusCode::BAD_REQUEST,
            RoninError::PolicyDenied(_) | RoninError::CapabilityDenied { .. } => StatusCode::FORBIDDEN,
            RoninError::CircuitOpen { .. } => StatusCode::SERVICE_UNAVAILABLE,
            RoninError::Provider { .. } => StatusCode::BAD_GATEWAY,
            RoninError::Unsupported(_) => StatusCode::NOT_IMPLEMENTED,
            _ => StatusCode::INTERNAL_SERVER_ERROR,
        };
        let message = self.scheduler().services().redactor.scrub(&e.to_string());
        ApiError { status, message }
    }

    /// Mutations always need the token; reads need it only off loopback.
    fn authorize(&self, headers: &HeaderMap, mutation: bool) -> std::result::Result<(), ApiError> {
        let Some(expected) = &self.0.config.token else {
            if mutation {
                return Err(ApiError {
                    status: StatusCode::FORBIDDEN,
                    message: "this API is read-only: start it with RONIN_API_TOKEN set to allow changes".into(),
                });
            }
            return Ok(());
        };
        if !mutation && self.0.loopback {
            return Ok(());
        }
        let presented = headers
            .get(header::AUTHORIZATION)
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.strip_prefix("Bearer "))
            .unwrap_or_default();
        if constant_time_eq(presented.trim().as_bytes(), expected.expose().as_bytes()) {
            Ok(())
        } else {
            Err(ApiError {
                status: StatusCode::UNAUTHORIZED,
                message: "missing or wrong bearer token".into(),
            })
        }
    }
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() || a.is_empty() {
        return false;
    }
    a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

#[derive(Debug)]
pub struct ApiError {
    status: StatusCode,
    message: String,
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        (self.status, Json(json!({ "error": self.message }))).into_response()
    }
}

type ApiResult<T> = std::result::Result<Json<T>, ApiError>;

trait OrApi<T> {
    fn or_api(self, state: &ApiState) -> std::result::Result<T, ApiError>;
}

impl<T> OrApi<T> for Result<T> {
    fn or_api(self, state: &ApiState) -> std::result::Result<T, ApiError> {
        self.map_err(|e| state.err(e))
    }
}

fn bad_request(message: impl Into<String>) -> ApiError {
    ApiError {
        status: StatusCode::BAD_REQUEST,
        message: message.into(),
    }
}

/// The router, for embedding or for tests. [`serve`] adds the listener.
pub fn router(state: ApiState) -> Router {
    Router::new()
        .route("/", get(dashboard))
        .route("/app.js", get(dashboard_js))
        .route("/app.css", get(dashboard_css))
        .route("/healthz", get(healthz))
        .route("/api/status", get(status))
        .route("/api/tasks", get(list_tasks))
        .route("/api/history", get(history))
        .route("/api/tasks/{key}/timeline", get(task_timeline))
        .route("/api/tasks/{key}/artifacts/{id}", get(task_artifact))
        .route("/api/runs", get(list_runs).post(create_run))
        .route("/api/runs/{id}", get(get_run))
        .route("/api/runs/{id}/cancel", post(cancel_run))
        .route("/api/runs/{id}/requeue", post(requeue_run))
        .route("/api/runs/{id}/plan", post(plan_run))
        .route("/api/events", get(events))
        .route("/api/autopilot", get(autopilot_status).post(set_autopilot))
        .route("/api/sleep", get(sleep_status).post(set_sleep))
        .route("/api/drafts", get(list_drafts))
        .route("/api/drafts/{id}", get(get_draft))
        .route("/api/drafts/{id}/approve", post(approve_draft))
        .route("/api/drafts/{id}/reject", post(reject_draft))
        .route("/api/drafts/{id}/send", post(send_draft))
        .route("/api/prs/ready", post(mark_pr_ready))
        .route("/api/audit", get(audit))
        .route("/api/audit/verify", get(audit_verify))
        .layer(middleware::from_fn_with_state(state.clone(), guard_host))
        .with_state(state)
}

/// Serves until `shutdown` resolves. Refuses a non-loopback address without a token.
pub async fn serve(
    addr: SocketAddr,
    scheduler: Arc<Scheduler>,
    config: ApiConfig,
    shutdown: impl std::future::Future<Output = ()> + Send + 'static,
) -> Result<()> {
    let loopback = addr.ip().is_loopback();
    if !loopback && config.token.is_none() {
        return Err(RoninError::Config(format!(
            "refusing to serve on {addr} without RONIN_API_TOKEN: off loopback the token guards reads too"
        )));
    }
    let listener = tokio::net::TcpListener::bind(addr).await?;
    let bound = listener.local_addr()?;
    tracing::info!(%bound, read_only = config.token.is_none(), "API listening");
    let state = ApiState::new(scheduler, config, loopback);
    let app = router(state.clone());
    axum::serve(listener, app)
        .with_graceful_shutdown(async move {
            shutdown.await;
            state.0.closing.send_replace(true);
        })
        .await?;
    Ok(())
}

/// DNS rebinding: a page on `evil.example` resolving to 127.0.0.1 would otherwise read the API.
async fn guard_host(State(state): State<ApiState>, request: Request, next: Next) -> Response {
    if state.0.loopback {
        let host = request
            .headers()
            .get(header::HOST)
            .and_then(|h| h.to_str().ok())
            .unwrap_or("");
        if !is_loopback_host(host) {
            return ApiError {
                status: StatusCode::FORBIDDEN,
                message: format!("unexpected Host `{host}`"),
            }
            .into_response();
        }
    }
    let mut response = next.run(request).await;
    let headers = response.headers_mut();
    headers.insert("x-content-type-options", HeaderValue::from_static("nosniff"));
    headers.insert("x-frame-options", HeaderValue::from_static("DENY"));
    headers.insert("referrer-policy", HeaderValue::from_static("no-referrer"));
    headers.insert(
        "content-security-policy",
        HeaderValue::from_static("default-src 'self'; frame-ancestors 'none'; base-uri 'none'; form-action 'none'"),
    );
    response
}

fn is_loopback_host(host: &str) -> bool {
    let name = if let Some(rest) = host.strip_prefix('[') {
        rest.split(']').next().unwrap_or("")
    } else {
        host.rsplit_once(':').map_or(host, |(name, _)| name)
    };
    matches!(name.to_ascii_lowercase().as_str(), "localhost" | "127.0.0.1" | "::1")
}

// ---- dashboard ---------------------------------------------------------------------------------

async fn dashboard() -> impl IntoResponse {
    (
        [
            (header::CONTENT_TYPE, "text/html; charset=utf-8"),
            (header::CACHE_CONTROL, "no-store"),
        ],
        DASHBOARD_HTML,
    )
}

async fn dashboard_js() -> impl IntoResponse {
    (
        [
            (header::CONTENT_TYPE, "text/javascript; charset=utf-8"),
            (header::CACHE_CONTROL, "no-store"),
        ],
        DASHBOARD_JS,
    )
}

async fn dashboard_css() -> impl IntoResponse {
    (
        [
            (header::CONTENT_TYPE, "text/css; charset=utf-8"),
            (header::CACHE_CONTROL, "no-store"),
        ],
        DASHBOARD_CSS,
    )
}

// ---- reads -------------------------------------------------------------------------------------

async fn healthz() -> Json<Value> {
    Json(json!({ "ok": true, "version": env!("CARGO_PKG_VERSION") }))
}

async fn status(State(state): State<ApiState>, headers: HeaderMap) -> ApiResult<Value> {
    state.authorize(&headers, false)?;
    let services = state.scheduler().services();
    let runs = services.store.list_runs(&RunFilter::default()).await.or_api(&state)?;
    let mut counts = serde_json::Map::new();
    for run in &runs {
        let n = counts.entry(run.state.as_str()).or_insert(json!(0));
        *n = json!(n.as_u64().unwrap_or(0) + 1);
    }
    let pending = services
        .store
        .list_drafts(&DraftFilter {
            statuses: vec![DraftStatus::Pending],
            ..DraftFilter::default()
        })
        .await
        .or_api(&state)?
        .len();
    Ok(Json(json!({
        "version": env!("CARGO_PKG_VERSION"),
        "send_policy": services.gate.config().mode,
        "read_only": state.0.config.token.is_none(),
        "running_here": state.scheduler().running(),
        "runs": counts,
        "pending_drafts": pending,
    })))
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct ListQuery {
    limit: Option<usize>,
    /// Comma-separated states or statuses.
    state: Option<String>,
    status: Option<String>,
    task: Option<String>,
}

fn parse_list<T: std::str::FromStr<Err = RoninError>>(raw: Option<&str>) -> Result<Vec<T>> {
    raw.unwrap_or_default()
        .split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::parse)
        .collect()
}

async fn list_tasks(State(state): State<ApiState>, headers: HeaderMap, Query(q): Query<ListQuery>) -> ApiResult<Value> {
    state.authorize(&headers, false)?;
    let filter = TaskFilter {
        limit: Some(q.limit.unwrap_or(100).min(1000)),
        ..TaskFilter::default()
    };
    let tasks = state
        .scheduler()
        .services()
        .store
        .list_tasks(&filter)
        .await
        .or_api(&state)?;
    Ok(Json(json!(tasks)))
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct HistoryParams {
    /// Matches key, title, repo or assignee.
    q: Option<String>,
    outcome: Option<String>,
    mode: Option<String>,
    /// RFC 3339.
    since: Option<String>,
    include_idle: bool,
    limit: Option<usize>,
}

async fn history(
    State(state): State<ApiState>,
    headers: HeaderMap,
    Query(q): Query<HistoryParams>,
) -> ApiResult<Vec<TaskHistory>> {
    state.authorize(&headers, false)?;
    let blank = |s: Option<String>| s.filter(|s| !s.trim().is_empty());
    let since = blank(q.since)
        .map(|s| {
            chrono::DateTime::parse_from_rfc3339(s.trim())
                .map(|at| at.with_timezone(&chrono::Utc))
                .map_err(|_| bad_request(format!("since `{s}` is not an RFC 3339 time")))
        })
        .transpose()?;
    let query = HistoryQuery {
        text: blank(q.q),
        outcome: blank(q.outcome)
            .map(|o| o.parse::<Outcome>())
            .transpose()
            .or_api(&state)?,
        mode: blank(q.mode)
            .map(|m| m.parse::<ModeKind>())
            .transpose()
            .or_api(&state)?,
        since,
        include_idle: q.include_idle,
        limit: Some(q.limit.unwrap_or(200).min(2000)),
    };
    Ok(Json(
        timeline::history(&*state.scheduler().services().store, &query)
            .await
            .or_api(&state)?,
    ))
}

async fn task_timeline(
    State(state): State<ApiState>,
    headers: HeaderMap,
    Path(key): Path<String>,
) -> ApiResult<TaskTimeline> {
    state.authorize(&headers, false)?;
    let store = &*state.scheduler().services().store;
    let task = timeline::find_task(store, &key).await.or_api(&state)?;
    Ok(Json(timeline::task_timeline(store, &task).await.or_api(&state)?))
}

/// One artifact of the task in full (the timeline links artifacts by id).
async fn task_artifact(
    State(state): State<ApiState>,
    headers: HeaderMap,
    Path((key, id)): Path<(String, String)>,
) -> ApiResult<Artifact> {
    state.authorize(&headers, false)?;
    let id: ArtifactId = id.parse().or_api(&state)?;
    let store = &*state.scheduler().services().store;
    let task = timeline::find_task(store, &key).await.or_api(&state)?;
    store
        .list_artifacts(&ArtifactFilter {
            task_id: Some(task.id),
            ..ArtifactFilter::default()
        })
        .await
        .or_api(&state)?
        .into_iter()
        .find(|a| a.id == id)
        .map(Json)
        .ok_or_else(|| state.err(RoninError::not_found("artifact", id)))
}

async fn list_runs(
    State(state): State<ApiState>,
    headers: HeaderMap,
    Query(q): Query<ListQuery>,
) -> ApiResult<Vec<Run>> {
    state.authorize(&headers, false)?;
    let states: Vec<RunState> = parse_list(q.state.as_deref()).or_api(&state)?;
    let mut runs = state
        .scheduler()
        .services()
        .store
        .list_runs(&RunFilter {
            states,
            ..RunFilter::default()
        })
        .await
        .or_api(&state)?;
    if let Some(task) = q.task.as_deref() {
        runs.retain(|r| r.task_key.eq_ignore_ascii_case(task));
    }
    runs.reverse();
    runs.truncate(q.limit.unwrap_or(100).min(1000));
    Ok(Json(runs))
}

async fn get_run(State(state): State<ApiState>, headers: HeaderMap, Path(id): Path<String>) -> ApiResult<Value> {
    state.authorize(&headers, false)?;
    let id: RunId = id.parse().or_api(&state)?;
    let store = &state.scheduler().services().store;
    let run = store.get_run(id).await.or_api(&state)?;
    let steps = store.list_steps(id).await.or_api(&state)?;
    let artifacts = store
        .list_artifacts(&ArtifactFilter {
            run_id: Some(id),
            ..ArtifactFilter::default()
        })
        .await
        .or_api(&state)?;
    let drafts = store
        .list_drafts(&DraftFilter {
            run_id: Some(id),
            ..DraftFilter::default()
        })
        .await
        .or_api(&state)?;
    Ok(Json(
        json!({ "run": run, "steps": steps, "artifacts": artifacts, "drafts": drafts }),
    ))
}

async fn list_drafts(
    State(state): State<ApiState>,
    headers: HeaderMap,
    Query(q): Query<ListQuery>,
) -> ApiResult<Vec<Draft>> {
    state.authorize(&headers, false)?;
    let statuses: Vec<DraftStatus> = parse_list(q.status.as_deref()).or_api(&state)?;
    let filter = DraftFilter {
        statuses,
        limit: Some(q.limit.unwrap_or(100).min(1000)),
        ..DraftFilter::default()
    };
    Ok(Json(
        state
            .scheduler()
            .services()
            .store
            .list_drafts(&filter)
            .await
            .or_api(&state)?,
    ))
}

async fn get_draft(State(state): State<ApiState>, headers: HeaderMap, Path(id): Path<String>) -> ApiResult<Draft> {
    state.authorize(&headers, false)?;
    let id: DraftId = id.parse().or_api(&state)?;
    Ok(Json(
        state.scheduler().services().store.get_draft(id).await.or_api(&state)?,
    ))
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct AuditQuery {
    after: u64,
    limit: Option<usize>,
}

async fn audit(State(state): State<ApiState>, headers: HeaderMap, Query(q): Query<AuditQuery>) -> ApiResult<Value> {
    state.authorize(&headers, false)?;
    let entries = state
        .scheduler()
        .services()
        .store
        .list_audit(q.after, q.limit.unwrap_or(200).min(2000))
        .await
        .or_api(&state)?;
    Ok(Json(json!(entries)))
}

async fn audit_verify(State(state): State<ApiState>, headers: HeaderMap) -> ApiResult<Value> {
    state.authorize(&headers, false)?;
    match state.scheduler().services().store.verify_audit().await {
        Ok(entries) => Ok(Json(json!({ "ok": true, "entries": entries }))),
        Err(e @ RoninError::AuditChain { .. }) => Ok(Json(json!({ "ok": false, "error": e.to_string() }))),
        Err(e) => Err(state.err(e)),
    }
}

// ---- mutations ---------------------------------------------------------------------------------

#[derive(Debug, Deserialize)]
struct CreateRun {
    /// The tracker's key: `PROJ-42`.
    task: String,
    tracker: Option<TrackerKind>,
    mode: ModeKind,
    ask: Option<String>,
    #[serde(default)]
    dry_run: bool,
    /// `slack:#eng`: where the status card is drafted.
    reply_to: Option<String>,
    /// Pull the task from its tracker even if a copy is stored.
    #[serde(default)]
    refresh: bool,
    max_cost_usd: Option<f64>,
    max_llm_calls: Option<u32>,
    /// Start no earlier than this (RFC 3339). Absent or past: as soon as the lane is free.
    start_at: Option<DateTime<Utc>>,
}

/// How far ahead a run may be planned.
const MAX_PLAN_DAYS: i64 = 90;

fn plan_time(at: Option<DateTime<Utc>>) -> std::result::Result<Option<DateTime<Utc>>, ApiError> {
    match at {
        Some(at) if at > Utc::now() + chrono::Duration::days(MAX_PLAN_DAYS) => {
            Err(bad_request(format!("start_at is more than {MAX_PLAN_DAYS} days away")))
        }
        other => Ok(other),
    }
}

async fn create_run(
    State(state): State<ApiState>,
    headers: HeaderMap,
    Json(body): Json<CreateRun>,
) -> std::result::Result<(StatusCode, Json<Run>), ApiError> {
    state.authorize(&headers, true)?;
    let tracker = body.tracker.unwrap_or(state.0.config.default_tracker);
    let task = resolve_task(state.scheduler().services(), tracker, &body.task, body.refresh)
        .await
        .or_api(&state)?;
    let mut budget = state.0.config.default_budget.clone();
    if let Some(usd) = body.max_cost_usd {
        if !(usd.is_finite() && usd > 0.0) {
            return Err(bad_request("max_cost_usd must be a positive number"));
        }
        budget.max_cost = Some(Usd::from_dollars(usd));
    }
    if let Some(calls) = body.max_llm_calls {
        budget.max_llm_calls = Some(calls);
    }
    let mut request = RunRequest::new(body.mode);
    request.start_at = plan_time(body.start_at)?;
    request.budget = budget;
    request.dry_run = body.dry_run;
    request.ask = body.ask.filter(|a| !a.trim().is_empty());
    request.reply_to = body
        .reply_to
        .as_deref()
        .map(str::parse::<DraftTarget>)
        .transpose()
        .or_api(&state)?;
    let run = state.scheduler().enqueue(&task, request).await.or_api(&state)?;
    Ok((StatusCode::CREATED, Json(run)))
}

async fn cancel_run(State(state): State<ApiState>, headers: HeaderMap, Path(id): Path<String>) -> ApiResult<Value> {
    state.authorize(&headers, true)?;
    let id: RunId = id.parse().or_api(&state)?;
    let now = state.scheduler().cancel(id).await.or_api(&state)?;
    Ok(Json(json!({ "id": id, "state": now })))
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct RequeueBody {
    reason: Option<String>,
}

async fn requeue_run(
    State(state): State<ApiState>,
    headers: HeaderMap,
    Path(id): Path<String>,
    body: Option<Json<RequeueBody>>,
) -> ApiResult<Run> {
    state.authorize(&headers, true)?;
    let id: RunId = id.parse().or_api(&state)?;
    let reason = body
        .and_then(|b| b.0.reason)
        .unwrap_or_else(|| "requeued from the API".into());
    Ok(Json(state.scheduler().requeue(id, &reason).await.or_api(&state)?))
}

/// `GET /api/events`: Server-Sent Events, one `change` event per write to the store (its JSON is
/// [`ronin_core::events::Change`]), so a screen redraws when something happens instead of asking
/// every few seconds. `lagged` (data: how many were missed) means re-read everything. A comment
/// every 15 seconds keeps the connection open through idle hours.
async fn events(
    State(state): State<ApiState>,
    headers: HeaderMap,
) -> std::result::Result<Sse<impl Stream<Item = std::result::Result<Event, Infallible>>>, ApiError> {
    state.authorize(&headers, false)?;
    let changes = state.scheduler().services().subscribe();
    let closing = state.0.closing.subscribe();
    let stream = futures_util::stream::unfold((changes, closing), |(mut changes, mut closing)| async move {
        if *closing.borrow() {
            return None;
        }
        let event = tokio::select! {
            got = changes.recv() => match got {
                Ok(change) => Event::default()
                    .event("change")
                    .json_data(&change)
                    .unwrap_or_else(|_| Event::default().event("lagged").data("0")),
                Err(RecvError::Lagged(missed)) => Event::default().event("lagged").data(missed.to_string()),
                Err(RecvError::Closed) => return None,
            },
            _ = closing.changed() => return None,
        };
        Some((Ok(event), (changes, closing)))
    });
    Ok(Sse::new(stream).keep_alive(KeepAlive::new().interval(std::time::Duration::from_secs(15))))
}

async fn autopilot_status(
    State(state): State<ApiState>,
    headers: HeaderMap,
) -> ApiResult<ronin_scheduler::AutopilotStatus> {
    state.authorize(&headers, false)?;
    let scheduler = state.scheduler();
    Ok(Json(scheduler.autopilot().status(scheduler).await.or_api(&state)?))
}

/// `POST /api/autopilot`: `on` turns it on (or changes its settings while on) from the current
/// settings and whatever fields are given; an empty `only_label` or `assignee` clears it.
#[derive(Debug, Deserialize)]
struct AutopilotBody {
    on: bool,
    by: String,
    #[serde(default)]
    stop_current: bool,
    every_mins: Option<u32>,
    /// RFC 3339; `null` or absent: until turned off.
    until: Option<DateTime<Utc>>,
    max_tasks_per_day: Option<u32>,
    max_cost_per_day_usd: Option<f64>,
    max_tries: Option<u32>,
    only_label: Option<String>,
    skip_label: Option<String>,
    assignee: Option<String>,
    tracker: Option<TrackerKind>,
    /// `08:00-20:00`; empty or `any`: around the clock; absent: as it was.
    hours: Option<String>,
    weekdays_only: Option<bool>,
}

async fn set_autopilot(
    State(state): State<ApiState>,
    headers: HeaderMap,
    Json(body): Json<AutopilotBody>,
) -> ApiResult<ronin_scheduler::AutopilotStatus> {
    state.authorize(&headers, true)?;
    let by = decider(&body.by)?;
    let scheduler = state.scheduler();
    let autopilot = scheduler.autopilot();
    if !body.on {
        return Ok(Json(
            autopilot
                .turn_off(scheduler, &by, body.stop_current)
                .await
                .or_api(&state)?,
        ));
    }
    let current = autopilot.status(scheduler).await.or_api(&state)?.settings;
    let text = |v: Option<String>, old: Option<String>| match v {
        Some(v) if v.trim().is_empty() => None,
        Some(v) => Some(v.trim().to_string()),
        None => old,
    };
    let settings = ronin_scheduler::AutopilotSettings {
        every_mins: body.every_mins.unwrap_or(current.every_mins),
        until: body.until,
        max_tasks_per_day: body.max_tasks_per_day.unwrap_or(current.max_tasks_per_day),
        max_cost_per_day_usd: body.max_cost_per_day_usd.unwrap_or(current.max_cost_per_day_usd),
        max_tries: body.max_tries.unwrap_or(current.max_tries),
        only_label: text(body.only_label, current.only_label),
        skip_label: body.skip_label.map_or(current.skip_label, |l| l.trim().to_string()),
        assignee: text(body.assignee, current.assignee),
        tracker: body
            .tracker
            .or(current.tracker)
            .or(Some(state.0.config.default_tracker)),
        hours: match body.hours.as_deref() {
            Some(text) => ronin_scheduler::WorkHours::parse(text).or_api(&state)?,
            None => current.hours,
        },
        weekdays_only: body.weekdays_only.unwrap_or(current.weekdays_only),
    };
    Ok(Json(autopilot.turn_on(scheduler, settings, &by).await.or_api(&state)?))
}

async fn sleep_status(State(state): State<ApiState>, headers: HeaderMap) -> ApiResult<ronin_scheduler::SleepStatus> {
    state.authorize(&headers, false)?;
    Ok(Json(state.scheduler().sleep().status()))
}

/// `POST /api/sleep`: `asleep: true` puts Ronin to sleep until `until` (RFC 3339; absent: until
/// woken), letting the run working now finish unless `stop_current`; `asleep: false` wakes it.
#[derive(Debug, Deserialize)]
struct SleepBody {
    asleep: bool,
    by: String,
    until: Option<DateTime<Utc>>,
    #[serde(default)]
    stop_current: bool,
}

async fn set_sleep(
    State(state): State<ApiState>,
    headers: HeaderMap,
    Json(body): Json<SleepBody>,
) -> ApiResult<ronin_scheduler::SleepStatus> {
    state.authorize(&headers, true)?;
    let by = decider(&body.by)?;
    let scheduler = state.scheduler();
    let sleep = scheduler.sleep();
    let status = if body.asleep {
        sleep.sleep(scheduler, body.until, &by, body.stop_current).await
    } else {
        sleep.wake(scheduler, &by).await
    };
    Ok(Json(status.or_api(&state)?))
}

#[derive(Debug, Deserialize)]
struct PlanBody {
    /// `null` or absent: start as soon as the lane is free.
    start_at: Option<DateTime<Utc>>,
    /// Who changed it, as recorded in the audit log.
    by: String,
}

async fn plan_run(
    State(state): State<ApiState>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Json(body): Json<PlanBody>,
) -> ApiResult<Run> {
    state.authorize(&headers, true)?;
    let id: RunId = id.parse().or_api(&state)?;
    let by = decider(&body.by)?;
    let at = plan_time(body.start_at)?;
    Ok(Json(state.scheduler().replan(id, at, &by).await.or_api(&state)?))
}

#[derive(Debug, Deserialize)]
struct Decision {
    /// Who decides, as recorded in the audit log.
    by: String,
    note: Option<String>,
    /// Approve: also send right away.
    #[serde(default)]
    send: bool,
}

fn decider(by: &str) -> std::result::Result<String, ApiError> {
    let by = by.trim();
    if by.is_empty() || by.len() > 100 {
        return Err(bad_request("`by` must name the human deciding (1-100 characters)"));
    }
    Ok(by.to_string())
}

async fn approve_draft(
    State(state): State<ApiState>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Json(body): Json<Decision>,
) -> ApiResult<Draft> {
    state.authorize(&headers, true)?;
    let id: DraftId = id.parse().or_api(&state)?;
    let by = decider(&body.by)?;
    let services = state.scheduler().services();
    let approved = services
        .approve_draft(id, Approval::human(by.clone(), body.note))
        .await
        .or_api(&state)?;
    if !body.send {
        return Ok(Json(approved));
    }
    Ok(Json(
        services.send_draft(id, Actor::Human { id: by }).await.or_api(&state)?,
    ))
}

async fn reject_draft(
    State(state): State<ApiState>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Json(body): Json<Decision>,
) -> ApiResult<Draft> {
    state.authorize(&headers, true)?;
    let id: DraftId = id.parse().or_api(&state)?;
    let by = decider(&body.by)?;
    Ok(Json(
        state
            .scheduler()
            .services()
            .reject_draft(id, &by, body.note)
            .await
            .or_api(&state)?,
    ))
}

async fn send_draft(
    State(state): State<ApiState>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Json(body): Json<Decision>,
) -> ApiResult<Draft> {
    state.authorize(&headers, true)?;
    let id: DraftId = id.parse().or_api(&state)?;
    let by = decider(&body.by)?;
    Ok(Json(
        state
            .scheduler()
            .services()
            .send_draft(id, Actor::Human { id: by })
            .await
            .or_api(&state)?,
    ))
}

#[derive(Debug, Deserialize)]
struct MarkReadyBody {
    /// The PR's URL, or `owner/repo#N`.
    pr: String,
    /// The human approving it for review, as recorded in the audit log.
    by: String,
}

/// A reviewer approves a draft PR Ronin opened: it leaves draft on the code host. Never merges.
async fn mark_pr_ready(
    State(state): State<ApiState>,
    headers: HeaderMap,
    Json(body): Json<MarkReadyBody>,
) -> ApiResult<ronin_scheduler::MarkReady> {
    state.authorize(&headers, true)?;
    let by = decider(&body.by)?;
    Ok(Json(
        ronin_scheduler::mark_ready(state.scheduler().services(), &body.pr, &by, "approved over the API")
            .await
            .or_api(&state)?,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn loopback_hosts() {
        for ok in [
            "localhost",
            "localhost:7878",
            "127.0.0.1:7878",
            "[::1]:7878",
            "LOCALHOST",
        ] {
            assert!(is_loopback_host(ok), "{ok}");
        }
        for bad in ["", "evil.example", "evil.example:7878", "127.0.0.1.nip.io", "[::2]:1"] {
            assert!(!is_loopback_host(bad), "{bad}");
        }
    }

    #[test]
    fn token_compare() {
        assert!(constant_time_eq(b"abc", b"abc"));
        assert!(!constant_time_eq(b"abc", b"abd"));
        assert!(!constant_time_eq(b"", b""));
        assert!(!constant_time_eq(b"ab", b"abc"));
    }
}
