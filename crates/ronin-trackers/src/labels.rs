//! Reading meaning out of free-form labels, for trackers without typed fields for it (GitHub
//! Issues has no kind, priority or workflow state; Linear has no kind).
//!
//! Labels are compared case-insensitively with a `kind:`, `type:`, `priority:` or `status:`
//! style prefix removed, so `Type: Bug`, `type/bug` and `bug` all read as a bug.

use ronin_core::task::{Priority, TaskKind, TaskStatus};

use crate::jira::priority_of;

/// `prefix: value`, `prefix/value`, `prefix-value` → `value`, lowercased.
fn value_of(label: &str, prefixes: &[&str]) -> Option<String> {
    let lower = label.trim().to_lowercase();
    prefixes.iter().find_map(|p| {
        let rest = lower.strip_prefix(p)?;
        let rest = rest.trim_start_matches([':', '/', '-', ' ', '=']);
        (rest.len() < lower.len() - p.len() && !rest.is_empty()).then(|| rest.to_string())
    })
}

/// The label's meaningful part: `Type: Bug` → `bug`, `bug` → `bug`.
fn normalised(label: &str, prefixes: &[&str]) -> String {
    value_of(label, prefixes).unwrap_or_else(|| label.trim().to_lowercase())
}

pub fn kind_of(labels: &[String]) -> Option<TaskKind> {
    const RULES: &[(&[&str], TaskKind)] = &[
        (&["bug", "defect", "regression", "crash"], TaskKind::Bug),
        (&["epic"], TaskKind::Epic),
        (
            &["enhancement", "feature", "feature request", "story", "user story"],
            TaskKind::Story,
        ),
        (&["spike", "research", "investigation"], TaskKind::Spike),
        (
            &[
                "chore",
                "maintenance",
                "tech debt",
                "tech-debt",
                "refactor",
                "dependencies",
            ],
            TaskKind::Chore,
        ),
        (&["task"], TaskKind::Task),
    ];
    let names: Vec<String> = labels
        .iter()
        .map(|l| normalised(l, &["kind", "type", "issue type"]))
        .collect();
    RULES
        .iter()
        .find(|(words, _)| names.iter().any(|n| words.contains(&n.as_str())))
        .map(|(_, kind)| *kind)
}

/// `P0`..`P4`, `priority: high`, `priority/critical`, `urgent`, `critical`.
pub fn priority_from(labels: &[String]) -> Priority {
    labels
        .iter()
        .filter_map(|l| {
            let lower = l.trim().to_lowercase();
            let bytes = lower.as_bytes();
            let p_level = bytes.len() >= 2
                && bytes[0] == b'p'
                && bytes[1].is_ascii_digit()
                && bytes.get(2).is_none_or(|b| !b.is_ascii_alphanumeric());
            if p_level {
                return Some(priority_of(&lower[..2]));
            }
            if let Some(rest) = value_of(&lower, &["priority", "prio"]) {
                return Some(priority_of(&rest)).filter(|p| *p != Priority::Unknown);
            }
            matches!(lower.as_str(), "critical" | "urgent" | "blocker").then_some(Priority::Highest)
        })
        .max_by_key(|p| rank(*p))
        .unwrap_or(Priority::Unknown)
}

fn rank(priority: Priority) -> u8 {
    match priority {
        Priority::Unknown => 0,
        Priority::Lowest => 1,
        Priority::Low => 2,
        Priority::Medium => 3,
        Priority::High => 4,
        Priority::Highest => 5,
    }
}

/// A workflow label on an open item (`in progress`, `status: blocked`), with the label itself.
/// The most advanced state wins when several are set: blocked, then review, then progress.
pub fn status_from(labels: &[String]) -> Option<(TaskStatus, &str)> {
    const RULES: &[(&[&str], TaskStatus)] = &[
        (
            &["blocked", "on hold", "on-hold", "waiting", "waiting for info"],
            TaskStatus::Blocked,
        ),
        (
            &[
                "in review",
                "in-review",
                "needs review",
                "needs-review",
                "review",
                "ready for review",
            ],
            TaskStatus::InReview,
        ),
        (
            &[
                "in progress",
                "in-progress",
                "wip",
                "doing",
                "started",
                "work in progress",
            ],
            TaskStatus::InProgress,
        ),
        (
            &["backlog", "icebox", "triage", "needs triage", "needs-triage"],
            TaskStatus::Backlog,
        ),
    ];
    let names: Vec<(String, &str)> = labels
        .iter()
        .map(|l| (normalised(l, &["status", "state", "workflow"]), l.as_str()))
        .collect();
    RULES.iter().find_map(|(words, status)| {
        names
            .iter()
            .find(|(n, _)| words.contains(&n.as_str()))
            .map(|(_, label)| (*status, *label))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn l(names: &[&str]) -> Vec<String> {
        names.iter().map(|s| (*s).to_string()).collect()
    }

    #[test]
    fn kinds_from_labels() {
        assert_eq!(kind_of(&l(&["backend", "Bug"])), Some(TaskKind::Bug));
        assert_eq!(kind_of(&l(&["type: enhancement"])), Some(TaskKind::Story));
        assert_eq!(kind_of(&l(&["kind/chore"])), Some(TaskKind::Chore));
        assert_eq!(kind_of(&l(&["Spike"])), Some(TaskKind::Spike));
        assert_eq!(kind_of(&l(&["epic", "feature"])), Some(TaskKind::Epic));
        assert_eq!(kind_of(&l(&["debugging"])), None, "no substring matches");
        assert_eq!(kind_of(&[]), None);
    }

    #[test]
    fn priorities_from_labels() {
        assert_eq!(priority_from(&l(&["P0"])), Priority::Highest);
        assert_eq!(priority_from(&l(&["p1"])), Priority::High);
        assert_eq!(priority_from(&l(&["P2 - normal"])), Priority::Medium);
        assert_eq!(priority_from(&l(&["P3"])), Priority::Low);
        assert_eq!(priority_from(&l(&["priority: high"])), Priority::High);
        assert_eq!(priority_from(&l(&["priority/critical"])), Priority::Highest);
        assert_eq!(priority_from(&l(&["urgent"])), Priority::Highest);
        assert_eq!(priority_from(&l(&["p3", "P1"])), Priority::High, "highest wins");
        assert_eq!(priority_from(&l(&["python", "priority"])), Priority::Unknown);
    }

    #[test]
    fn statuses_from_labels() {
        assert_eq!(
            status_from(&l(&["bug", "Status: In Progress"])),
            Some((TaskStatus::InProgress, "Status: In Progress"))
        );
        assert_eq!(
            status_from(&l(&["in progress", "blocked"])).map(|s| s.0),
            Some(TaskStatus::Blocked)
        );
        assert_eq!(
            status_from(&l(&["needs-review"])).map(|s| s.0),
            Some(TaskStatus::InReview)
        );
        assert_eq!(status_from(&l(&["bug"])), None);
    }
}
