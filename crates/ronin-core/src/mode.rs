//! Modes and the mode contract: what each mode may and may not do.
//!
//! The contract is data, not prose, so [`crate::context::RunContext`] can enforce it on every
//! call. A mode that needs something outside its list gets `CapabilityDenied` (or an escalation
//! for out-of-contract file changes) and an audit entry.

use serde::Serialize;

str_enum! {
    pub enum ModeKind {
        Development => "development",
        Analysis => "analysis",
        Tester => "tester",
        BugFix => "bug_fix",
        Review => "review",
        Docs => "docs",
        Triage => "triage",
        StatusReporter => "status_reporter",
    }
}

str_enum! {
    pub enum Capability {
        ReadTracker => "read_tracker",
        ReadRepo => "read_repo",
        ReadMemory => "read_memory",
        WriteMemory => "write_memory",
        RunCommands => "run_commands",
        WriteCode => "write_code",
        WriteTests => "write_tests",
        WriteDocs => "write_docs",
        Commit => "commit",
        OpenDraftPr => "open_draft_pr",
        /// Draft comments on the task or a PR (JiraComment, PrComment).
        DraftComment => "draft_comment",
        /// Draft chat or email messages (Slack, Teams, Email).
        DraftMessage => "draft_message",
    }
}

/// The human-readable side of the contract, shown in `ronin run --help` and PR bodies.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct ModeContract {
    pub does: &'static str,
    pub does_not: &'static str,
}

impl ModeKind {
    pub fn capabilities(self) -> &'static [Capability] {
        use Capability::*;
        match self {
            Self::Development | Self::BugFix => &[
                ReadTracker,
                ReadRepo,
                ReadMemory,
                WriteMemory,
                RunCommands,
                WriteCode,
                WriteTests,
                WriteDocs,
                Commit,
                OpenDraftPr,
                DraftMessage,
            ],
            Self::Tester => &[
                ReadTracker,
                ReadRepo,
                ReadMemory,
                WriteMemory,
                RunCommands,
                WriteTests,
                Commit,
                OpenDraftPr,
                DraftMessage,
            ],
            Self::Docs => &[
                ReadTracker,
                ReadRepo,
                ReadMemory,
                WriteMemory,
                RunCommands,
                WriteDocs,
                Commit,
                OpenDraftPr,
                DraftMessage,
            ],
            Self::Analysis => &[
                ReadTracker,
                ReadRepo,
                ReadMemory,
                WriteMemory,
                RunCommands,
                DraftMessage,
            ],
            Self::Review => &[
                ReadTracker,
                ReadRepo,
                ReadMemory,
                WriteMemory,
                RunCommands,
                DraftComment,
                DraftMessage,
            ],
            Self::Triage => &[ReadTracker, ReadMemory, WriteMemory, DraftComment, DraftMessage],
            Self::StatusReporter => &[ReadTracker, ReadRepo, ReadMemory, WriteMemory, DraftMessage],
        }
    }

    pub fn allows(self, capability: Capability) -> bool {
        self.capabilities().contains(&capability)
    }

    /// Modes that change the repository. The scheduler runs these one at a time per repo.
    pub fn writes_repo(self) -> bool {
        self.allows(Capability::Commit)
    }

    pub fn contract(self) -> ModeContract {
        let (does, does_not) = match self {
            Self::Development => (
                "Implement the ticket, add tests, open a draft PR",
                "Refactor unrelated code or touch migrations without an explicit ask",
            ),
            Self::Analysis => ("Produce a report: risks, hotspots, dependency impact", "Change code"),
            Self::Tester => (
                "Add or augment tests and report coverage",
                "Change production logic (a real bug found by a test is escalated)",
            ),
            Self::BugFix => (
                "Reproduce, bisect, minimal fix, regression test, draft PR",
                "Clean up while it is there",
            ),
            Self::Review => (
                "Draft review comments with severity tags",
                "Approve, request changes, or push to the branch",
            ),
            Self::Docs => ("Update README, CHANGELOG and ADRs, generate API docs", "Touch code"),
            Self::Triage => ("Classify, label, estimate and route", "Assign or close without a human"),
            Self::StatusReporter => (
                "Reconcile live state with memory and answer the question",
                "Speculate beyond the evidence",
            ),
        };
        ModeContract { does, does_not }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_mode_spellings() {
        for s in ["BugFix", "bug-fix", "bug_fix", "bugfix"] {
            assert_eq!(s.parse::<ModeKind>().unwrap(), ModeKind::BugFix);
        }
        assert_eq!("status reporter".parse::<ModeKind>().unwrap(), ModeKind::StatusReporter);
    }

    #[test]
    fn read_only_modes_cannot_commit() {
        for mode in [
            ModeKind::Analysis,
            ModeKind::Review,
            ModeKind::Triage,
            ModeKind::StatusReporter,
        ] {
            assert!(!mode.writes_repo(), "{mode}");
            assert!(!mode.allows(Capability::WriteCode), "{mode}");
        }
        assert!(!ModeKind::Tester.allows(Capability::WriteCode));
        assert!(!ModeKind::Docs.allows(Capability::WriteCode));
    }

    #[test]
    fn every_mode_can_report() {
        for mode in ModeKind::ALL {
            assert!(mode.allows(Capability::DraftMessage), "{mode}");
            assert!(mode.allows(Capability::ReadMemory), "{mode}");
        }
    }
}
