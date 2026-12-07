//! Following a draft PR after Ronin opened it: marked ready, checks, review, merged or closed.
//!
//! Ronin's work ends at the draft, but whether a task is done does not. This pass asks the code
//! host for the live state of every PR a run opened that is not merged or closed yet, and records
//! each change as a `pr_updated` audit entry on that run. Timelines and the history read those
//! entries, so "merged three hours after Ronin opened it" needs nothing stored elsewhere. It only
//! reads from the host: it never changes a PR.

use std::collections::{HashMap, HashSet};

use ronin_core::audit::{Actor, AuditAction, AuditEntry};
use ronin_core::context::Services;
use ronin_core::ids::{RunId, TaskId};
use ronin_core::policy::Approval;
use ronin_core::repo::{RepoRef, ScmKind};
use ronin_core::run::Run;
use ronin_core::timeline::{self, PrInfo};
use ronin_core::traits::scm::{ChecksState, PullRequest, ReviewState};
use ronin_core::traits::store::RunFilter;
use ronin_core::{Result, RoninError};
use serde::Serialize;
use serde_json::json;

/// What one pass found.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct PrSyncReport {
    /// Open PRs asked about.
    pub checked: usize,
    /// PR URLs whose state changed, with the new state.
    pub updated: Vec<String>,
    /// PR URLs that could not be read, with why.
    pub failed: Vec<String>,
}

/// `none` and unset mean the same: nothing known.
fn same(seen: Option<&str>, live: &str) -> bool {
    seen.unwrap_or("none") == live
}

fn changed(seen: &PrInfo, live: &PullRequest) -> bool {
    seen.state != live.state.as_str()
        || !same(seen.checks.as_deref(), live.checks.as_str())
        || !same(seen.review.as_deref(), live.review.as_str())
}

/// `https://github.com/acme/api/pull/17` (any page under it), `acme/api#17` or
/// `github:acme/api#17`.
pub fn parse_pr_ref(text: &str) -> Result<(RepoRef, u64)> {
    let text = text.trim();
    let invalid = || RoninError::invalid_input(format!("expected a PR URL or owner/repo#N, got `{text}`"));
    if let Some(rest) = text.strip_prefix("https://").or_else(|| text.strip_prefix("http://")) {
        let parts: Vec<&str> = rest.trim_end_matches('/').split('/').collect();
        if let [_host, owner, name, "pull", number, ..] = parts.as_slice() {
            let number = number.parse().map_err(|_| invalid())?;
            return Ok((RepoRef::new(ScmKind::GitHub, *owner, *name), number));
        }
        return Err(invalid());
    }
    let (repo, number) = text.rsplit_once('#').ok_or_else(invalid)?;
    Ok((repo.parse()?, number.parse().map_err(|_| invalid())?))
}

/// What [`mark_ready`] did.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct MarkReady {
    pub pull_request: PullRequest,
    /// False when it was not a draft any more: nothing changed.
    pub changed: bool,
}

/// A human takes a draft PR Ronin opened out of draft. Recorded in the audit log under `who`, on
/// the timeline of the task whose run opened it. `how` says where they did it (`ronin pr
/// mark-ready`, the desktop app).
pub async fn mark_ready(services: &Services, pr: &str, who: &str, how: &str) -> Result<MarkReady> {
    let (repo, number) = parse_pr_ref(pr)?;
    let scm = services.scm(repo.provider)?;
    let current = scm.get_pull_request(&repo, number).await?;
    if !current.is_draft() {
        return Ok(MarkReady {
            pull_request: current,
            changed: false,
        });
    }
    let approval = Approval::human(who.to_string(), Some(how.to_string()));
    let ready = scm.mark_ready(&current, &approval).await?;
    let mut entry = AuditEntry::new(
        Actor::Human { id: who.to_string() },
        AuditAction::PrMarkedReady,
        ready.url.clone(),
    )
    .with_details(json!({ "number": ready.number, "repo": repo.to_string() }));
    if let Some((run, task)) = run_for_pull_request(services, &ready.url).await? {
        entry = entry.with_run(run).with_task(task);
    }
    services.store.append(entry).await?;
    Ok(MarkReady {
        pull_request: ready,
        changed: true,
    })
}

/// The run that opened the PR at `url`, if a run did.
pub async fn run_for_pull_request(services: &Services, url: &str) -> Result<Option<(RunId, TaskId)>> {
    let runs = services.store.list_runs(&RunFilter::default()).await?;
    let ids: HashSet<RunId> = runs.iter().map(|r| r.id).collect();
    let task_of: HashMap<RunId, TaskId> = runs.iter().map(|r| (r.id, r.task_id)).collect();
    Ok(timeline::audit_for_runs(&*services.store, &ids)
        .await?
        .into_iter()
        .rev()
        .find(|e| e.action == AuditAction::PrOpened && e.subject == url)
        .and_then(|e| e.run_id)
        .and_then(|id| task_of.get(&id).map(|task| (id, *task))))
}

/// Checks every PR Ronin opened that is still a draft or open, and records what changed.
pub async fn sync_pull_requests(services: &Services) -> Result<PrSyncReport> {
    let runs = services.store.list_runs(&RunFilter::default()).await?;
    let by_id: HashMap<RunId, &Run> = runs.iter().map(|r| (r.id, r)).collect();
    let ids: HashSet<RunId> = by_id.keys().copied().collect();
    let audit: Vec<AuditEntry> = timeline::audit_for_runs(&*services.store, &ids)
        .await?
        .into_iter()
        .filter(|e| {
            matches!(
                e.action,
                AuditAction::PrOpened | AuditAction::PrUpdated | AuditAction::PrMarkedReady
            )
        })
        .collect();
    let mut per_run: HashMap<RunId, Vec<&AuditEntry>> = HashMap::new();
    for entry in &audit {
        if let Some(id) = entry.run_id {
            per_run.entry(id).or_default().push(entry);
        }
    }

    // One check per PR, even when several runs point at it: the latest seen state wins.
    let mut open: HashMap<String, (&Run, PrInfo)> = HashMap::new();
    for (id, entries) in &per_run {
        let (Some(run), Some(pr)) = (by_id.get(id), timeline::pr_info(entries)) else {
            continue;
        };
        if run.repo.is_none() || pr.number == 0 || matches!(pr.state.as_str(), "merged" | "closed") {
            continue;
        }
        match open.get(&pr.url) {
            Some((_, kept)) if kept.updated_at >= pr.updated_at => {}
            _ => {
                open.insert(pr.url.clone(), (*run, pr));
            }
        }
    }

    let mut report = PrSyncReport::default();
    let mut work: Vec<(String, (&Run, PrInfo))> = open.into_iter().collect();
    work.sort_by(|a, b| a.0.cmp(&b.0));
    for (url, (run, seen)) in work {
        let Some(repo) = &run.repo else { continue };
        let Ok(scm) = services.scm(repo.provider) else {
            continue; // the host is not configured in this process; nothing to ask
        };
        report.checked += 1;
        let live = match scm.get_pull_request(repo, seen.number).await {
            Ok(live) => live,
            Err(e) => {
                tracing::warn!(pr = %url, error = %e, "could not read pull request");
                report.failed.push(format!("{url}: {e}"));
                continue;
            }
        };
        if !changed(&seen, &live) {
            continue;
        }
        let details = json!({
            "number": live.number,
            "state": live.state,
            "checks": (live.checks != ChecksState::None).then_some(live.checks),
            "review": (live.review != ReviewState::None).then_some(live.review),
            "merged_at": live.merged_at,
            "previous": seen.state,
        });
        let entry = AuditEntry::new(Actor::System, AuditAction::PrUpdated, url.clone())
            .with_run(run.id)
            .with_task(run.task_id)
            .with_details(details);
        services.store.append(entry).await?;
        tracing::info!(pr = %url, from = %seen.state, to = %live.state, checks = %live.checks, "pull request changed");
        report.updated.push(format!("{url}: {}", live.state));
    }
    Ok(report)
}
