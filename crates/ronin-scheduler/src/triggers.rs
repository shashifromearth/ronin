//! Triggers: a label or a comment on the code host that asks Ronin for a run.
//!
//! A developer labels an issue `ronin:fix`, or comments `/ronin fix` (`/ronin triage`,
//! `/ronin review` on a pull request…), and a run is queued as if they had typed `ronin run`.
//! Sources ([`TriggerSource`]) only report what happened; everything that decides whether it
//! starts a run lives here, the same for every host:
//!
//! * **Who may ask.** Only logins in `allowed_users` (default: `me`, the token's own owner), or,
//!   when `allow_collaborators` is set, people the host says have access to the repository. A
//!   stranger's `/ronin fix` on a public repository is refused and recorded, never run.
//! * **Once.** Every event acted on or refused is recorded in the audit log under its event id,
//!   so a restart, a slow poll or an overlapping window never starts the same run twice.
//! * **Limits.** At most `max_runs_per_hour` triggered runs; a cost cap below `[budget]`; one
//!   run at a time per issue and mode. Editing an old comment never triggers.
//! * **Drafts only.** Runs end in a draft PR or draft comments, like any other run: Triage and
//!   Review draft on the thread they were asked on, and those drafts wait at the send gate.

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::sync::Arc;

use chrono::{DateTime, Duration as ChronoDuration, Utc};
use ronin_core::audit::{Actor, AuditAction, AuditEntry};
use ronin_core::budget::{Budget, Usd};
use ronin_core::ids::RunId;
use ronin_core::mode::ModeKind;
use ronin_core::run::RunState;
use ronin_core::task::{ExternalRef, Task};
use ronin_core::traits::store::RunFilter;
use ronin_core::traits::trigger::{TriggerEvent, TriggerKind, TriggerSource};
use ronin_core::{Result, RoninError};
use serde::Serialize;
use serde_json::json;
use tokio::sync::Mutex;

use crate::{ACTIVE, RunRequest, Scheduler, resolve_task};

/// Polls start this far apart in the past, so an event stamped just before the previous poll
/// (host clocks, replication lag) is still seen. Ids keep the overlap from acting twice.
const OVERLAP_SECS: i64 = 120;
/// `lookback_mins` beyond a week is cut to a week.
const MAX_LOOKBACK_MINS: u64 = 7 * 24 * 60;

/// What may trigger a run, and how often. Built from `[triggers]`.
#[derive(Debug, Clone)]
pub struct TriggerConfig {
    /// How often `ronin serve` polls. 0 turns polling off (`ronin triggers poll` still works).
    pub poll_secs: u64,
    /// The comment prefix: `/ronin`.
    pub command: String,
    /// Words after the prefix and the mode each starts (`fix` → development). A mode's own name
    /// also works (`/ronin bug_fix`).
    pub commands: BTreeMap<String, ModeKind>,
    /// Labels and the mode each starts (`ronin:fix` → development).
    pub labels: BTreeMap<String, ModeKind>,
    /// Logins that may trigger runs; `me` is the token's owner.
    pub allowed_users: Vec<String>,
    /// Also accept anyone the host says has access to the repository.
    pub allow_collaborators: bool,
    /// Triggered runs per rolling hour, across sources. 0: no limit.
    pub max_runs_per_hour: u32,
    /// `[budget]`, for triggered runs.
    pub budget: Budget,
    /// A lower cost cap for triggered runs.
    pub max_cost: Option<Usd>,
    /// On the first poll after start, how far back to look (at most a week).
    pub lookback_mins: u64,
}

impl Default for TriggerConfig {
    fn default() -> Self {
        let modes = |pairs: &[(&str, ModeKind)]| pairs.iter().map(|(k, m)| ((*k).to_string(), *m)).collect();
        Self {
            poll_secs: 60,
            command: "/ronin".into(),
            commands: modes(&[
                ("fix", ModeKind::Development),
                ("implement", ModeKind::Development),
                ("bugfix", ModeKind::BugFix),
                ("test", ModeKind::Tester),
                ("docs", ModeKind::Docs),
                ("analyze", ModeKind::Analysis),
                ("triage", ModeKind::Triage),
                ("review", ModeKind::Review),
                ("status", ModeKind::StatusReporter),
            ]),
            labels: modes(&[
                ("ronin:fix", ModeKind::Development),
                ("ronin:triage", ModeKind::Triage),
                ("ronin:review", ModeKind::Review),
            ]),
            allowed_users: vec!["me".into()],
            allow_collaborators: false,
            max_runs_per_hour: 4,
            budget: Budget::default(),
            max_cost: None,
            lookback_mins: 60,
        }
    }
}

/// What became of one event addressed to Ronin.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(tag = "decision", rename_all = "snake_case")]
pub enum TriggerDecision {
    Queued {
        run: RunId,
        mode: ModeKind,
    },
    /// `ronin triggers check`: would have queued, changed nothing.
    WouldQueue {
        mode: ModeKind,
    },
    Refused {
        reason: String,
    },
}

#[derive(Debug, Clone, Serialize)]
pub struct TriggerOutcome {
    pub event: TriggerEvent,
    pub decision: TriggerDecision,
}

/// One poll of one source.
#[derive(Debug, Clone, Default, Serialize)]
pub struct TriggerReport {
    pub source: String,
    /// Events the source returned, addressed to Ronin or not.
    pub polled: usize,
    /// Events addressed to Ronin and not handled before.
    pub outcomes: Vec<TriggerOutcome>,
    /// Why the source, or an event, could not be read; retried next poll.
    pub failed: Vec<String>,
}

#[derive(Default)]
struct State {
    loaded_seq: u64,
    seen: HashSet<String>,
    /// When triggered runs were queued, for the hourly limit.
    recent: VecDeque<DateTime<Utc>>,
    since: HashMap<String, DateTime<Utc>>,
    me: HashMap<String, String>,
}

/// What a label or comment asks for: a mode and the rest of the comment.
type Ask = std::result::Result<(ModeKind, Option<String>), String>;

/// The sources and what they may trigger. `Scheduler::with_triggers` takes it; `serve` polls.
pub struct Triggers {
    sources: Vec<Arc<dyn TriggerSource>>,
    config: TriggerConfig,
    state: Mutex<State>,
}

impl Triggers {
    pub fn new(sources: Vec<Arc<dyn TriggerSource>>, config: TriggerConfig) -> Self {
        Self {
            sources,
            config,
            state: Mutex::new(State::default()),
        }
    }

    pub fn config(&self) -> &TriggerConfig {
        &self.config
    }

    pub fn sources(&self) -> impl Iterator<Item = &str> {
        self.sources.iter().map(|s| s.name())
    }

    /// Each source's name and the login its token belongs to: `ronin config check`.
    pub async fn whoami(&self) -> Vec<(String, Result<String>)> {
        let mut out = Vec::new();
        for source in &self.sources {
            out.push((source.name().to_string(), source.whoami().await));
        }
        out
    }

    /// The mode and ask a label or comment names; `None` when it is not addressed to Ronin.
    pub fn ask_of(&self, event: &TriggerEvent) -> Option<Ask> {
        match event.kind {
            TriggerKind::Label => self
                .config
                .labels
                .iter()
                .find(|(label, _)| label.eq_ignore_ascii_case(event.text.trim()))
                .map(|(_, mode)| Ok((*mode, None))),
            TriggerKind::Comment => self.command_of(&event.text),
        }
    }

    /// `/ronin fix with the rest`: the command on the comment's first non-empty line. Quoted
    /// lines (`> /ronin fix`) and mentions mid-sentence are not commands.
    fn command_of(&self, body: &str) -> Option<Ask> {
        let prefix = self.config.command.trim();
        if prefix.is_empty() {
            return None;
        }
        let body = body.trim_start();
        let (first, more) = body.split_once('\n').unwrap_or((body, ""));
        let first = first.trim();
        let head = first.get(..prefix.len())?;
        let after = &first[prefix.len()..];
        if !head.eq_ignore_ascii_case(prefix) || after.chars().next().is_some_and(|c| !c.is_whitespace()) {
            return None;
        }
        let after = after.trim();
        let (word, rest) = after.split_once(char::is_whitespace).unwrap_or((after, ""));
        if word.is_empty() {
            return Some(Err(format!("`{prefix}` needs a command: {}", self.known())));
        }
        let mode = self
            .config
            .commands
            .iter()
            .find(|(w, _)| w.eq_ignore_ascii_case(word))
            .map(|(_, mode)| *mode)
            .or_else(|| word.parse::<ModeKind>().ok());
        let Some(mode) = mode else {
            return Some(Err(format!("unknown command `{word}`; known: {}", self.known())));
        };
        let ask = [rest.trim(), more.trim()]
            .iter()
            .filter(|s| !s.is_empty())
            .copied()
            .collect::<Vec<_>>()
            .join("\n");
        Some(Ok((mode, (!ask.is_empty()).then_some(ask))))
    }

    fn known(&self) -> String {
        self.config.commands.keys().cloned().collect::<Vec<_>>().join(", ")
    }

    fn allowed(&self, event: &TriggerEvent, me: Option<&str>) -> bool {
        let actor = event.actor.trim();
        self.config.allowed_users.iter().any(|user| {
            let user = user.trim().trim_start_matches('@');
            if user.eq_ignore_ascii_case("me") {
                me.is_some_and(|me| me.eq_ignore_ascii_case(actor))
            } else {
                user.eq_ignore_ascii_case(actor)
            }
        }) || (self.config.allow_collaborators && event.actor_has_access)
    }

    fn wants_me(&self) -> bool {
        self.config
            .allowed_users
            .iter()
            .any(|u| u.trim().trim_start_matches('@').eq_ignore_ascii_case("me"))
    }

    /// Reads trigger entries written since the last look: what was handled, and when runs were
    /// queued (for the hourly limit). Covers other processes and restarts.
    async fn load(&self, scheduler: &Scheduler, state: &mut State) -> Result<()> {
        const PAGE: usize = 500;
        loop {
            let page = scheduler.services.store.list_audit(state.loaded_seq, PAGE).await?;
            let Some(last) = page.last() else { break };
            state.loaded_seq = last.seq;
            for sealed in &page {
                let e = &sealed.entry;
                match e.action {
                    AuditAction::TriggerReceived => {
                        state.seen.insert(e.subject.clone());
                        state.recent.push_back(e.at);
                    }
                    AuditAction::TriggerRefused => {
                        state.seen.insert(e.subject.clone());
                    }
                    _ => {}
                }
            }
            if page.len() < PAGE {
                break;
            }
        }
        let hour_ago = Utc::now() - ChronoDuration::hours(1);
        while state.recent.front().is_some_and(|at| *at < hour_ago) {
            state.recent.pop_front();
        }
        Ok(())
    }

    /// One pass over every source. With `queue` false nothing is queued or recorded: what
    /// would happen, for `ronin triggers check`.
    pub async fn poll(&self, scheduler: &Scheduler, queue: bool) -> Result<Vec<TriggerReport>> {
        let mut state = self.state.lock().await;
        self.load(scheduler, &mut state).await?;
        let mut reports = Vec::new();
        for source in &self.sources {
            reports.push(self.poll_source(scheduler, source.as_ref(), &mut state, queue).await);
        }
        Ok(reports)
    }

    async fn poll_source(
        &self,
        scheduler: &Scheduler,
        source: &dyn TriggerSource,
        state: &mut State,
        queue: bool,
    ) -> TriggerReport {
        let name = source.name().to_string();
        let mut report = TriggerReport {
            source: name.clone(),
            ..TriggerReport::default()
        };
        if self.wants_me() && !state.me.contains_key(&name) {
            match source.whoami().await {
                Ok(login) => {
                    state.me.insert(name.clone(), login);
                }
                Err(e) => {
                    report.failed.push(format!("who owns the {name} token: {e}"));
                    return report;
                }
            }
        }
        let started = Utc::now();
        let since = state.since.get(&name).copied().unwrap_or_else(|| {
            let mins = self.config.lookback_mins.min(MAX_LOOKBACK_MINS);
            started - ChronoDuration::minutes(i64::try_from(mins).unwrap_or_default())
        });
        let events = match source.poll(since).await {
            Ok(events) => events,
            Err(e) => {
                report.failed.push(e.to_string());
                return report;
            }
        };
        report.polled = events.len();
        let mut retry = false;
        for event in events {
            if state.seen.contains(&event.id) {
                continue;
            }
            let Some(ask) = self.ask_of(&event) else { continue };
            match self.decide(scheduler, source, state, &event, ask, queue).await {
                Ok(decision) => {
                    if queue {
                        self.record(scheduler, &name, &event, &decision).await;
                        state.seen.insert(event.id.clone());
                        if matches!(decision, TriggerDecision::Queued { .. }) {
                            state.recent.push_back(Utc::now());
                        }
                    }
                    report.outcomes.push(TriggerOutcome { event, decision });
                }
                // The tracker or store failed: leave the event unhandled for the next poll.
                Err(e) => {
                    retry = true;
                    report.failed.push(format!("{}: {e}", event.url));
                }
            }
        }
        if queue && !retry {
            state
                .since
                .insert(name, started - ChronoDuration::seconds(OVERLAP_SECS));
        }
        report
    }

    async fn decide(
        &self,
        scheduler: &Scheduler,
        source: &dyn TriggerSource,
        state: &State,
        event: &TriggerEvent,
        ask: Ask,
        queue: bool,
    ) -> Result<TriggerDecision> {
        let refuse = |reason: String| Ok(TriggerDecision::Refused { reason });
        let (mode, extra) = match ask {
            Ok(ask) => ask,
            Err(reason) => return refuse(reason),
        };
        if !self.allowed(event, state.me.get(source.name()).map(String::as_str)) {
            return refuse(format!(
                "@{} may not start Ronin runs (not in [triggers] allowed_users)",
                event.actor
            ));
        }
        if event.is_pull_request && mode != ModeKind::Review {
            return refuse(format!(
                "only review runs start from a pull request; ask for `{mode}` on the issue"
            ));
        }
        let limit = self.config.max_runs_per_hour;
        if limit > 0 && state.recent.len() >= limit as usize {
            return refuse(format!(
                "the limit of {limit} triggered runs an hour is reached; trigger again later"
            ));
        }
        let key = event.key();
        if let Some(run) = active_run(scheduler, &key, mode).await? {
            return refuse(format!("a {mode} run for {key} is already queued or running ({run})"));
        }
        if !queue {
            return Ok(TriggerDecision::WouldQueue { mode });
        }

        let (task, ask) = if event.is_pull_request {
            // A pull request is not a tracker issue: the run gets a task naming it, and Review
            // finds the PR by the number in its ask.
            let mut task = Task::new(
                ExternalRef {
                    tracker: source.tracker(),
                    key: key.clone(),
                    url: Some(event.url.clone()),
                },
                format!("Pull request {key}"),
            )
            .with_repo(event.repo.clone());
            if let Some(found) = scheduler.services.store.find_task(source.tracker(), &key).await? {
                task.id = found.id;
            }
            let ask = match extra {
                Some(extra) => format!("review #{}\n{extra}", event.number),
                None => format!("review #{}", event.number),
            };
            (task, Some(ask))
        } else {
            let task = match resolve_task(&scheduler.services, source.tracker(), &key, true).await {
                Ok(task) => task,
                Err(RoninError::NotFound { .. }) => return refuse(format!("{key} is not an issue Ronin can read")),
                Err(e) => return Err(e),
            };
            (task, extra)
        };

        let mut request = RunRequest::new(mode);
        request.budget = self.config.budget.clone();
        if let Some(cap) = self.config.max_cost {
            request.budget.max_cost = Some(request.budget.max_cost.map_or(cap, |b| b.min(cap)));
        }
        // No reply target: Triage and Review draft on the issue or PR themselves, and the other
        // modes answer with a draft PR that links the issue.
        request.ask = ask;
        request.requested_by = Some(format!("{}:{}", source.name(), event.actor));
        let run = scheduler.enqueue(&task, request).await?;
        Ok(TriggerDecision::Queued { run: run.id, mode })
    }

    async fn record(&self, scheduler: &Scheduler, source: &str, event: &TriggerEvent, decision: &TriggerDecision) {
        let redact = |s: &str| scheduler.services.redactor.scrub(s);
        let mut details = json!({
            "source": source,
            "kind": event.kind,
            "key": event.key(),
            "actor": event.actor,
            "url": event.url,
            "text": redact(&clip(&event.text, 300)),
        });
        let actor = Actor::Human {
            id: format!("{source}:{}", event.actor),
        };
        let entry = match decision {
            TriggerDecision::Queued { run, mode } => {
                details["mode"] = json!(mode);
                let mut entry = AuditEntry::new(actor, AuditAction::TriggerReceived, event.id.clone()).with_run(*run);
                if let Ok(r) = scheduler.services.store.get_run(*run).await {
                    entry = entry.with_task(r.task_id);
                }
                entry
            }
            TriggerDecision::Refused { reason } => {
                details["reason"] = json!(reason);
                AuditEntry::new(actor, AuditAction::TriggerRefused, event.id.clone())
            }
            TriggerDecision::WouldQueue { .. } => return,
        };
        if let Err(e) = scheduler.services.store.append(entry.with_details(details)).await {
            tracing::warn!(event = %event.id, error = %e, "failed to record a trigger");
        }
        match decision {
            TriggerDecision::Queued { run, mode } => {
                tracing::info!(event = %event.id, actor = %event.actor, %mode, run = %run, "trigger queued a run");
            }
            TriggerDecision::Refused { reason } => {
                tracing::info!(event = %event.id, actor = %event.actor, %reason, "trigger refused");
            }
            TriggerDecision::WouldQueue { .. } => {}
        }
    }
}

fn clip(text: &str, max: usize) -> String {
    let text = text.trim();
    match text.char_indices().nth(max) {
        Some((i, _)) => format!("{}…", &text[..i]),
        None => text.to_string(),
    }
}

/// A queued or active run of `mode` on the task with this key.
async fn active_run(scheduler: &Scheduler, key: &str, mode: ModeKind) -> Result<Option<RunId>> {
    let mut states = vec![RunState::Queued];
    states.extend(ACTIVE);
    let runs = scheduler
        .services
        .store
        .list_runs(&RunFilter {
            states,
            ..RunFilter::default()
        })
        .await?;
    Ok(runs
        .into_iter()
        .find(|r| r.mode == mode && r.task_key.eq_ignore_ascii_case(key))
        .map(|r| r.id))
}

#[cfg(test)]
mod tests {
    use super::*;
    use ronin_core::repo::{RepoRef, ScmKind};

    fn triggers() -> Triggers {
        Triggers::new(Vec::new(), TriggerConfig::default())
    }

    fn event(kind: TriggerKind, text: &str) -> TriggerEvent {
        TriggerEvent {
            id: "e".into(),
            kind,
            repo: RepoRef::new(ScmKind::GitHub, "acme", "api"),
            number: 17,
            is_pull_request: false,
            actor: "Alice".into(),
            actor_has_access: false,
            text: text.into(),
            url: String::new(),
            at: Utc::now(),
        }
    }

    #[test]
    fn reads_commands_from_the_first_line_only() {
        let t = triggers();
        let ask = |body: &str| t.ask_of(&event(TriggerKind::Comment, body));
        assert_eq!(ask("/ronin fix"), Some(Ok((ModeKind::Development, None))));
        assert_eq!(
            ask("  /Ronin FIX keep the API stable\nand add a test"),
            Some(Ok((
                ModeKind::Development,
                Some("keep the API stable\nand add a test".into())
            )))
        );
        assert_eq!(ask("/ronin bug_fix"), Some(Ok((ModeKind::BugFix, None))));
        assert_eq!(ask("/ronin triage"), Some(Ok((ModeKind::Triage, None))));
        for not_ours in [
            "please /ronin fix",
            "> /ronin fix",
            "/roninfix",
            "thanks!\n/ronin fix",
            "",
        ] {
            assert_eq!(ask(not_ours), None, "{not_ours:?}");
        }
        assert!(matches!(ask("/ronin deploy"), Some(Err(r)) if r.contains("unknown command `deploy`")));
        assert!(matches!(ask("/ronin"), Some(Err(r)) if r.contains("needs a command")));
    }

    #[test]
    fn labels_map_to_modes() {
        let t = triggers();
        assert_eq!(
            t.ask_of(&event(TriggerKind::Label, "Ronin:Fix")),
            Some(Ok((ModeKind::Development, None)))
        );
        assert_eq!(t.ask_of(&event(TriggerKind::Label, "bug")), None);
    }

    #[test]
    fn only_allowed_people_may_ask() {
        let t = triggers();
        let e = event(TriggerKind::Comment, "/ronin fix");
        assert!(t.allowed(&e, Some("alice")), "me, any case");
        assert!(!t.allowed(&e, Some("bob")));
        assert!(!t.allowed(&e, None), "me unknown");
        let mut with_access = e.clone();
        with_access.actor_has_access = true;
        assert!(
            !t.allowed(&with_access, Some("bob")),
            "collaborators are off by default"
        );
        let open = Triggers::new(
            Vec::new(),
            TriggerConfig {
                allowed_users: vec!["@carol".into()],
                allow_collaborators: true,
                ..TriggerConfig::default()
            },
        );
        assert!(open.allowed(&with_access, None));
        assert!(!open.allowed(&e, None));
        let mut carol = e;
        carol.actor = "Carol".into();
        assert!(open.allowed(&carol, None));
    }
}
