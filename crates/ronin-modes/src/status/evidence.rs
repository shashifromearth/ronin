//! Evidence for a status answer: what was gathered, numbered so every claim can cite it, plus the
//! reconciliation signals that are plain facts and need no model to state.

use chrono::{DateTime, Utc};
use ronin_core::memory::RecallHit;
use ronin_core::run::{Run, RunState};
use ronin_core::task::{Task, TaskStatus};
use ronin_core::traits::scm::{ChecksState, PrState, PullRequest, ReviewState};
use serde::{Deserialize, Serialize};

const DESCRIPTION_CHARS: usize = 1_200;
const MEMORY_CHARS: usize = 500;
const PR_BODY_CHARS: usize = 300;
/// A ticket that is still open with no tracker activity for this long gets flagged.
pub const STALE_DAYS: i64 = 14;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Source {
    /// Fetched from the tracker during this run.
    Tracker,
    /// The tracker could not be reached: Ronin's last pulled copy.
    TrackerSnapshot,
    PullRequest,
    RoninRun,
    Memory,
}

impl Source {
    /// Live sources decide what is true *now*; the others explain *why*.
    pub fn is_live(self) -> bool {
        matches!(self, Source::Tracker | Source::PullRequest)
    }

    pub fn label(self) -> &'static str {
        match self {
            Source::Tracker => "tracker, live",
            Source::TrackerSnapshot => "tracker, snapshot",
            Source::PullRequest => "pull request, live",
            Source::RoninRun => "ronin run",
            Source::Memory => "memory",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Evidence {
    pub id: String,
    pub source: Source,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub at: Option<DateTime<Utc>>,
    /// One line, used in prompts and in the card's Proof.
    pub summary: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub detail: String,
    /// A URL, run id or memory source a human can follow.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reference: Option<String>,
}

impl Evidence {
    pub fn proof_line(&self) -> String {
        match &self.reference {
            Some(r) => format!("[{}] {} ({r})", self.id, self.summary),
            None => format!("[{}] {}", self.id, self.summary),
        }
    }
}

/// Everything gathered for one status question. Failed lookups are named in `gaps`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Gathered {
    pub task: Task,
    pub task_live: bool,
    pub prs: Vec<PullRequest>,
    /// `false` when the PR lookup failed or no repository is mapped: absence proves nothing.
    pub prs_checked: bool,
    pub runs: Vec<Run>,
    pub memories: Vec<RecallHit>,
    pub gaps: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EvidencePack {
    pub items: Vec<Evidence>,
    pub tracker: String,
    pub prs: Vec<String>,
    pub runs: Vec<String>,
}

impl EvidencePack {
    pub fn get(&self, id: &str) -> Option<&Evidence> {
        self.items.iter().find(|e| e.id == id)
    }
}

/// A fact computed from evidence, with the evidence it rests on and the action it suggests.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Signal {
    pub text: String,
    /// Lower is more urgent; picks the recommended next step.
    pub rank: u8,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next: Option<String>,
}

pub fn truncate(text: &str, max: usize) -> String {
    let text = text.trim();
    match text.char_indices().nth(max) {
        Some((i, _)) => format!("{}…", text[..i].trim_end()),
        None => text.to_string(),
    }
}

fn date(at: DateTime<Utc>) -> String {
    at.format("%Y-%m-%d %H:%M UTC").to_string()
}

pub fn build(g: &Gathered) -> EvidencePack {
    let mut items = Vec::new();
    let t = &g.task;
    let mut detail = truncate(&t.description, DESCRIPTION_CHARS);
    if !t.acceptance_criteria.is_empty() {
        detail.push_str("\nAcceptance criteria:\n");
        detail.push_str(
            &t.acceptance_criteria
                .iter()
                .map(|c| format!("- {c}"))
                .collect::<Vec<_>>()
                .join("\n"),
        );
    }
    let tracker = Evidence {
        id: "E1".into(),
        source: if g.task_live {
            Source::Tracker
        } else {
            Source::TrackerSnapshot
        },
        at: Some(t.updated_at),
        summary: format!(
            "{} \"{}\" is {} ({}), priority {}, assignee {}, last updated {}",
            t.key(),
            t.title,
            if t.raw_status.is_empty() {
                t.status.as_str()
            } else {
                &t.raw_status
            },
            t.status,
            t.priority,
            t.assignee.as_deref().unwrap_or("none"),
            date(t.updated_at)
        ),
        detail,
        reference: t.external.url.clone(),
    };
    items.push(tracker);

    let mut prs = Vec::new();
    for pr in &g.prs {
        let id = format!("E{}", items.len() + 1);
        let merged = pr
            .merged_at
            .map(|m| format!(", merged {}", date(m)))
            .unwrap_or_default();
        items.push(Evidence {
            id: id.clone(),
            source: Source::PullRequest,
            at: Some(pr.updated_at),
            summary: format!(
                "PR #{} \"{}\" is {}, checks {}, review {}{merged}",
                pr.number, pr.title, pr.state, pr.checks, pr.review
            ),
            detail: truncate(&pr.body, PR_BODY_CHARS),
            reference: Some(pr.url.clone()),
        });
        prs.push(id);
    }

    let mut runs = Vec::new();
    for run in &g.runs {
        let id = format!("E{}", items.len() + 1);
        let outcome = run
            .error
            .as_deref()
            .or(run.summary.as_deref())
            .map(|s| format!(": {}", truncate(s, 200)));
        items.push(Evidence {
            id: id.clone(),
            source: Source::RoninRun,
            at: Some(run.finished_at.unwrap_or(run.updated_at)),
            summary: format!(
                "Ronin {} run {} {}{}",
                run.mode,
                run.id,
                run.state,
                outcome.unwrap_or_default()
            ),
            detail: String::new(),
            reference: Some(run.id.to_string()),
        });
        runs.push(id);
    }

    for hit in &g.memories {
        let record = &hit.record;
        let id = format!("E{}", items.len() + 1);
        items.push(Evidence {
            id,
            source: Source::Memory,
            at: Some(record.metadata.created_at),
            summary: format!(
                "{} memory: {}",
                record.kind,
                truncate(&record.text.replace('\n', " "), 120)
            ),
            detail: truncate(&record.text, MEMORY_CHARS),
            reference: Some(record.metadata.source.clone().unwrap_or_else(|| record.id.to_string())),
        });
    }

    EvidencePack {
        items,
        tracker: "E1".into(),
        prs,
        runs,
    }
}

fn open(pr: &PullRequest) -> bool {
    matches!(pr.state, PrState::Draft | PrState::Open)
}

/// The reconciliation rules. Each is a fact readable straight off the evidence.
pub fn signals(g: &Gathered, pack: &EvidencePack, now: DateTime<Utc>) -> Vec<Signal> {
    let t = &g.task;
    let e1 = &pack.tracker;
    let raw = if t.raw_status.is_empty() {
        t.status.as_str()
    } else {
        t.raw_status.as_str()
    };
    let mut out = Vec::new();
    let mut push = |rank: u8, text: String, next: Option<String>| out.push(Signal { text, rank, next });

    if let Some((run, id)) = g.runs.iter().zip(&pack.runs).max_by_key(|(r, _)| r.created_at)
        && matches!(run.state, RunState::Blocked | RunState::Failed)
    {
        let why = run
            .error
            .as_deref()
            .or(run.summary.as_deref())
            .unwrap_or("no reason recorded");
        push(
            1,
            format!(
                "Last Ronin run {} ended {}: {} [{id}]",
                run.id,
                run.state,
                truncate(why, 160)
            ),
            Some(format!("Resolve what blocked run {}, then re-queue it", run.id)),
        );
    }
    for (pr, id) in g.prs.iter().zip(&pack.prs) {
        if open(pr) && pr.review == ReviewState::ChangesRequested {
            push(
                2,
                format!("Changes requested on PR #{} [{id}]", pr.number),
                Some(format!("Address the review feedback on PR #{}", pr.number)),
            );
        }
        if open(pr) && pr.checks == ChecksState::Failing {
            push(
                2,
                format!("PR #{} has failing checks [{id}]", pr.number),
                Some(format!("Fix the failing checks on PR #{}", pr.number)),
            );
        }
        if t.status.is_terminal() && open(pr) {
            push(
                3,
                format!(
                    "{} is {raw} but PR #{} is still {} [{e1}][{id}]",
                    t.key(),
                    pr.number,
                    pr.state
                ),
                Some(format!("Merge or close PR #{}", pr.number)),
            );
        }
        if !t.status.is_terminal() && pr.state == PrState::Merged {
            push(
                3,
                format!(
                    "PR #{} is merged but {} is still {raw} [{id}][{e1}]",
                    pr.number,
                    t.key()
                ),
                Some(format!("Move {} to done in the tracker", t.key())),
            );
        }
    }
    if t.status == TaskStatus::Blocked {
        push(2, format!("{} is marked {raw} in the tracker [{e1}]", t.key()), None);
    }
    if g.prs_checked && g.prs.is_empty() && matches!(t.status, TaskStatus::InProgress | TaskStatus::InReview) {
        push(
            4,
            format!("{} is {raw} but no pull request mentions it [{e1}]", t.key()),
            Some(format!(
                "Ask {} for an update",
                t.assignee.as_deref().unwrap_or("the assignee")
            )),
        );
    }
    let idle = (now - t.updated_at).num_days();
    if !t.status.is_terminal() && idle >= STALE_DAYS {
        push(
            5,
            format!("No tracker activity on {} for {idle} days [{e1}]", t.key()),
            None,
        );
    }
    out.sort_by_key(|s| s.rank);
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Duration;
    use ronin_core::budget::Budget;
    use ronin_core::mock::{MockScm, sample_task};
    use ronin_core::mode::ModeKind;

    fn gathered(status: TaskStatus, prs: Vec<PullRequest>) -> Gathered {
        let mut task = sample_task("PROJ-42", "Add login rate limit");
        task.status = status;
        task.raw_status = match status {
            TaskStatus::Done => "Done".into(),
            TaskStatus::InProgress => "In Progress".into(),
            _ => "To Do".into(),
        };
        Gathered {
            task,
            task_live: true,
            prs_checked: true,
            prs,
            runs: Vec::new(),
            memories: Vec::new(),
            gaps: Vec::new(),
        }
    }

    fn pr(n: u64, state: PrState, checks: ChecksState) -> PullRequest {
        let repo = sample_task("X-1", "x").repo.unwrap();
        let mut pr = MockScm::pull_request(&repo, n, "ronin/feat/proj-42", "feat: rate limit", state);
        pr.checks = checks;
        pr
    }

    #[test]
    fn numbers_evidence_in_a_stable_order() {
        let mut g = gathered(
            TaskStatus::InProgress,
            vec![pr(17, PrState::Draft, ChecksState::Passing)],
        );
        g.runs.push(Run::new(&g.task, ModeKind::Development, Budget::default()));
        let pack = build(&g);
        assert_eq!(
            pack.items.iter().map(|e| e.id.as_str()).collect::<Vec<_>>(),
            ["E1", "E2", "E3"]
        );
        assert_eq!(
            (pack.prs.clone(), pack.runs.clone()),
            (vec!["E2".to_string()], vec!["E3".to_string()])
        );
        assert!(
            pack.items[0]
                .summary
                .starts_with("PROJ-42 \"Add login rate limit\" is In Progress (in_progress)")
        );
        assert!(pack.items[0].detail.contains("Acceptance criteria:\n- returns 429"));
        assert!(
            pack.items[1]
                .summary
                .contains("PR #17 \"feat: rate limit\" is draft, checks passing")
        );
    }

    #[test]
    fn flags_mismatches_between_ticket_and_prs() {
        let now = ronin_core::time::now();
        let g = gathered(TaskStatus::Done, vec![pr(17, PrState::Open, ChecksState::Failing)]);
        let s = signals(&g, &build(&g), now);
        let texts: Vec<&str> = s.iter().map(|s| s.text.as_str()).collect();
        assert_eq!(
            texts,
            [
                "PR #17 has failing checks [E2]",
                "PROJ-42 is Done but PR #17 is still open [E1][E2]"
            ]
        );
        assert_eq!(s[0].next.as_deref(), Some("Fix the failing checks on PR #17"));

        let mut merged = pr(18, PrState::Merged, ChecksState::Passing);
        merged.merged_at = Some(now);
        let g = gathered(TaskStatus::InProgress, vec![merged]);
        let s = signals(&g, &build(&g), now);
        assert_eq!(s[0].text, "PR #18 is merged but PROJ-42 is still In Progress [E2][E1]");
    }

    #[test]
    fn absence_of_prs_counts_only_when_checked() {
        let now = ronin_core::time::now();
        let mut g = gathered(TaskStatus::InProgress, Vec::new());
        assert_eq!(
            signals(&g, &build(&g), now)[0].text,
            "PROJ-42 is In Progress but no pull request mentions it [E1]"
        );
        g.prs_checked = false;
        assert!(signals(&g, &build(&g), now).is_empty());
    }

    #[test]
    fn flags_blocked_runs_and_stale_tickets() {
        let mut g = gathered(TaskStatus::Todo, Vec::new());
        g.task.updated_at = ronin_core::time::now() - Duration::days(20);
        let mut run = Run::new(&g.task, ModeKind::Development, Budget::default());
        run.state = RunState::Blocked;
        run.error = Some("BLOCKED · change touches auth · approval".into());
        g.runs.push(run);
        let s = signals(&g, &build(&g), ronin_core::time::now());
        assert_eq!(s.len(), 2);
        assert!(
            s[0].text.starts_with("Last Ronin run run_")
                && s[0]
                    .text
                    .ends_with("ended blocked: BLOCKED · change touches auth · approval [E2]")
        );
        assert_eq!(s[1].text, "No tracker activity on PROJ-42 for 20 days [E1]");
    }

    #[test]
    fn truncates_on_char_boundaries() {
        assert_eq!(truncate("héllo wörld", 5), "héllo…");
        assert_eq!(truncate("  short ", 10), "short");
    }
}
