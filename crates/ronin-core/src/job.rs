//! What kind of job a task is, in plain words, and the mode that does it. Picked from the task
//! itself (its type, labels and title), so a person starting a task never chooses a mode, and
//! Autopilot picks exactly as the desktop's Today screen does.

use crate::mode::ModeKind;
use crate::task::{Task, TaskKind};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Job {
    FixBug,
    Change,
    AddChecks,
    WriteDocs,
    Answer,
}

impl Job {
    /// From the task's type, labels and title.
    pub fn of(task: &Task) -> Self {
        let has = |words: &[&str]| {
            task.labels.iter().any(|l| {
                let l = l.to_lowercase();
                words.iter().any(|w| l == *w || l.ends_with(&format!(":{w}")))
            })
        };
        if has(&["docs", "documentation"]) {
            Self::WriteDocs
        } else if has(&["test", "tests", "testing"]) {
            Self::AddChecks
        } else if has(&["question"]) || task.kind == TaskKind::Spike || task.title.trim_end().ends_with('?') {
            Self::Answer
        } else if has(&["bug"]) || task.kind == TaskKind::Bug {
            Self::FixBug
        } else {
            Self::Change
        }
    }

    pub fn mode(self) -> ModeKind {
        match self {
            Self::FixBug => ModeKind::BugFix,
            Self::Change => ModeKind::Development,
            Self::AddChecks => ModeKind::Tester,
            Self::WriteDocs => ModeKind::Docs,
            Self::Answer => ModeKind::Triage,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::FixBug => "Fix a bug",
            Self::Change => "Make a change",
            Self::AddChecks => "Add checks",
            Self::WriteDocs => "Write docs",
            Self::Answer => "Answer a question",
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::task::{ExternalRef, TrackerKind};

    #[test]
    fn the_job_comes_from_the_task() {
        let task = |title: &str| Task::new(ExternalRef::new(TrackerKind::GitHub, "acme/a#1"), title);
        let mut t = task("Names ending in & Co don't match");
        t.kind = TaskKind::Bug;
        assert_eq!(Job::of(&t), Job::FixBug);
        t.labels = vec!["docs".into()];
        assert_eq!(Job::of(&t), Job::WriteDocs);
        assert_eq!(Job::of(&task("When does review happen?")).mode(), ModeKind::Triage);
        assert_eq!(Job::of(&task("Show the invoice number")), Job::Change);
    }
}
