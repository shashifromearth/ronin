//! A client for Ronin's own HTTP API (`ronin serve --api`), on this computer only.
//!
//! The desktop app does nothing Ronin's API doesn't: runs are queued, drafts approved and sent,
//! through the same send gate and audit log as the CLI.

use std::time::Duration;

use chrono::{DateTime, Utc};
use ronin_core::draft::Draft;
use ronin_core::mode::ModeKind;
use ronin_core::run::Run;
use ronin_core::task::{Task, TrackerKind};
use ronin_core::timeline::{TaskHistory, TaskTimeline};
use serde::de::DeserializeOwned;
use serde_json::{Value, json};

#[derive(Clone)]
pub struct Api {
    base: String,
    token: String,
    http: reqwest::Client,
    /// For the event stream, which stays open: no overall timeout, only one to connect.
    stream: reqwest::Client,
}

/// No event, not even the keep-alive Ronin sends every 15 seconds, for this long: the
/// connection is dead (the computer slept, say) and is opened again.
const SILENCE: Duration = Duration::from_secs(45);

impl Api {
    pub fn new(base: String, token: String) -> Self {
        let http = reqwest::Client::builder()
            .timeout(Duration::from_secs(30))
            .no_proxy()
            .build()
            .unwrap_or_default();
        let stream = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(10))
            .no_proxy()
            .build()
            .unwrap_or_default();
        Self {
            base,
            token,
            http,
            stream,
        }
    }

    /// Which engine this is (each start gets a new port).
    pub fn base(&self) -> &str {
        &self.base
    }

    /// Follows Ronin's `/api/events`: `heard(true)` for each change it announces (and once
    /// connected, since anything may have changed before), `heard(false)` for its keep-alive,
    /// which says the stream is still there. Returns when the connection ends. Err `too old`:
    /// this Ronin has no event stream, so the window keeps asking on its own.
    pub async fn follow(&self, mut heard: impl FnMut(bool)) -> Result<(), String> {
        let mut response = self
            .stream
            .get(format!("{}/api/events", self.base))
            .bearer_auth(&self.token)
            .send()
            .await
            .map_err(|_| "Ronin isn't answering right now.".to_string())?;
        if response.status() == reqwest::StatusCode::NOT_FOUND {
            return Err("too old".into());
        }
        if !response.status().is_success() {
            return Err(format!("Ronin's events answered {}", response.status()));
        }
        heard(true);
        loop {
            match tokio::time::timeout(SILENCE, response.chunk()).await {
                Ok(Ok(Some(chunk))) => {
                    // Keep-alives are comment lines (`:`); every real event has an `event:` line.
                    heard(chunk.windows(6).any(|w| w == b"event:"));
                }
                Ok(Ok(None)) | Ok(Err(_)) | Err(_) => return Ok(()),
            }
        }
    }

    async fn read<T: DeserializeOwned>(response: reqwest::Response) -> Result<T, String> {
        let status = response.status();
        if !status.is_success() {
            let text = response.text().await.unwrap_or_default();
            return Err(message(status.as_u16(), &text));
        }
        response
            .json::<T>()
            .await
            .map_err(|e| format!("Ronin gave an answer this app doesn't understand ({e})"))
    }

    async fn get<T: DeserializeOwned>(&self, path: &str) -> Result<T, String> {
        let response = self
            .http
            .get(format!("{}{path}", self.base))
            .bearer_auth(&self.token)
            .send()
            .await
            .map_err(|_| "Ronin isn't answering right now.".to_string())?;
        Self::read(response).await
    }

    async fn post<T: DeserializeOwned>(&self, path: &str, body: Value) -> Result<T, String> {
        let response = self
            .http
            .post(format!("{}{path}", self.base))
            .bearer_auth(&self.token)
            .json(&body)
            .send()
            .await
            .map_err(|_| "Ronin isn't answering right now.".to_string())?;
        Self::read(response).await
    }

    pub async fn healthy(&self) -> bool {
        matches!(self.http.get(format!("{}/healthz", self.base)).send().await, Ok(r) if r.status().is_success())
    }

    pub async fn tasks(&self) -> Result<Vec<Task>, String> {
        self.get("/api/tasks?limit=300").await
    }

    pub async fn runs(&self) -> Result<Vec<Run>, String> {
        self.get("/api/runs?limit=300").await
    }

    pub async fn pending_drafts(&self) -> Result<Vec<Draft>, String> {
        self.get("/api/drafts?status=pending").await
    }

    /// Queues a run. `ask` is what a person told Ronin on top of the task; `start_at` plans it
    /// for later (Ronin keeps it queued until then).
    pub async fn start(
        &self,
        key: &str,
        tracker: TrackerKind,
        mode: ModeKind,
        ask: Option<&str>,
        start_at: Option<DateTime<Utc>>,
    ) -> Result<Run, String> {
        let mut body = json!({ "task": key, "tracker": tracker, "mode": mode });
        if let Some(ask) = ask.map(str::trim).filter(|a| !a.is_empty()) {
            body["ask"] = json!(ask);
        }
        if let Some(at) = start_at {
            body["start_at"] = json!(at);
        }
        self.post("/api/runs", body).await
    }

    /// Autopilot's status and report. Err `too old` from a Ronin without Autopilot.
    pub async fn autopilot(&self) -> Result<Value, String> {
        self.get("/api/autopilot").await.map_err(too_old)
    }

    /// Turns Autopilot on (with `settings` merged in) or off, under `by`.
    pub async fn set_autopilot(&self, on: bool, by: &str, mut settings: Value) -> Result<Value, String> {
        if !settings.is_object() {
            settings = json!({});
        }
        settings["on"] = json!(on);
        settings["by"] = json!(by);
        self.post("/api/autopilot", settings).await.map_err(too_old)
    }

    /// Whether Ronin is asleep, and until when. Err `too old` from a Ronin without sleep.
    pub async fn sleep(&self) -> Result<Value, String> {
        self.get("/api/sleep").await.map_err(too_old)
    }

    /// Puts Ronin to sleep until `until` (`None`: until woken), or wakes it, under `by`.
    pub async fn set_sleep(
        &self,
        asleep: bool,
        by: &str,
        until: Option<DateTime<Utc>>,
        stop_current: bool,
    ) -> Result<Value, String> {
        self.post(
            "/api/sleep",
            json!({ "asleep": asleep, "by": by, "until": until, "stop_current": stop_current }),
        )
        .await
        .map_err(too_old)
    }

    /// Changes when a queued run starts (`None`: now), under `by`.
    pub async fn plan(&self, run_id: &str, start_at: Option<DateTime<Utc>>, by: &str) -> Result<Run, String> {
        self.post(
            &format!("/api/runs/{}/plan", enc(run_id)),
            json!({ "start_at": start_at, "by": by }),
        )
        .await
        .map_err(|e| {
            if e.contains("status 404") || e.contains("status 405") {
                "This copy of Ronin is too old to change a start time. Update Ronin.".into()
            } else {
                e
            }
        })
    }

    pub async fn cancel(&self, run_id: &str) -> Result<Value, String> {
        self.post(&format!("/api/runs/{}/cancel", enc(run_id)), json!({})).await
    }

    pub async fn timeline(&self, key: &str) -> Result<TaskTimeline, String> {
        self.get(&format!("/api/tasks/{}/timeline", enc(key))).await
    }

    pub async fn history(&self, q: Option<&str>, outcome: Option<&str>) -> Result<Vec<TaskHistory>, String> {
        let mut path = "/api/history?limit=500".to_string();
        if let Some(q) = q.map(str::trim).filter(|q| !q.is_empty()) {
            path.push_str(&format!("&q={}", enc(q)));
        }
        if let Some(o) = outcome.filter(|o| !o.is_empty()) {
            path.push_str(&format!("&outcome={}", enc(o)));
        }
        self.get(&path).await
    }

    /// `{"ok": true, "entries": N}` or `{"ok": false, "error": …}`.
    pub async fn audit_verify(&self) -> Result<Value, String> {
        self.get("/api/audit/verify").await
    }

    /// The reviewer approves a draft PR: it leaves draft on the code host, under `by`.
    pub async fn mark_ready(&self, pr_url: &str, by: &str) -> Result<Value, String> {
        self.post("/api/prs/ready", json!({ "pr": pr_url, "by": by }))
            .await
            .map_err(|e| {
                if e.contains("status 404") || e.contains("status 405") {
                    "This copy of Ronin is too old to approve from here. Update Ronin, or run `ronin pr mark-ready` in a terminal.".into()
                } else {
                    e
                }
            })
    }

    /// Approves the draft's exact current text under `by` and sends it.
    pub async fn approve_and_send(&self, draft_id: &str, by: &str) -> Result<Draft, String> {
        self.post(
            &format!("/api/drafts/{draft_id}/approve"),
            json!({ "by": by, "send": true }),
        )
        .await
    }

    pub async fn requeue(&self, run_id: &str) -> Result<Run, String> {
        self.post(
            &format!("/api/runs/{run_id}/requeue"),
            json!({ "reason": "Try again, from Ronin Desktop" }),
        )
        .await
    }
}

fn too_old(e: String) -> String {
    if e.contains("status 404") || e.contains("status 405") {
        "too old".into()
    } else {
        e
    }
}

/// Percent-encodes everything but letters, digits and `-._~`, for one path segment or query value.
pub fn enc(text: &str) -> String {
    text.bytes()
        .map(|b| match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => (b as char).to_string(),
            _ => format!("%{b:02X}"),
        })
        .collect()
}

/// The API's own message when it gave one (`{"message": …}`), else a plain sentence.
fn message(status: u16, body: &str) -> String {
    let said = serde_json::from_str::<Value>(body)
        .ok()
        .and_then(|v| v.get("message").and_then(Value::as_str).map(str::to_string));
    match said {
        Some(m) if !m.is_empty() => m,
        _ => format!("Ronin couldn't do that (status {status})."),
    }
}

#[cfg(test)]
mod tests {
    use super::{enc, message};

    #[test]
    fn keys_with_slashes_and_hashes_stay_one_segment() {
        assert_eq!(enc("acme/api#12"), "acme%2Fapi%2312");
        assert_eq!(enc("PAY-41"), "PAY-41");
    }

    #[test]
    fn the_apis_own_words_are_shown() {
        assert_eq!(
            message(400, r#"{"error":"bad_request","message":"no such task"}"#),
            "no such task"
        );
        assert_eq!(message(502, "<html>"), "Ronin couldn't do that (status 502).");
    }
}
