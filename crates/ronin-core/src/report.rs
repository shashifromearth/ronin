//! The fixed output formats from the Ronin operating contract (System.md): the status card, the
//! one-line escalation, and the `RONIN_DONE` terminator the orchestrator parses.

use std::fmt;
use std::str::FromStr;

use serde::{Deserialize, Serialize};

use crate::budget::BudgetLimit;
use crate::ids::RunId;
use crate::mode::{Capability, ModeKind};
use crate::safety::{ChangeRisk, SensitiveArea};
use crate::{Result, RoninError};

/// ```text
/// Ask:     <one line: what the human wanted>
/// Done:    - <what was actually done, with evidence>
/// Proof:   <PR link, test summary, run id, memory refs>
/// Risks:   <what could break, open questions, follow-ups>
/// Next:    <one line: what the human should do>
/// ```
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct StatusCard {
    pub ask: String,
    pub done: Vec<String>,
    pub proof: Vec<String>,
    pub risks: Vec<String>,
    pub next: String,
}

impl fmt::Display for StatusCard {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut lines = Vec::new();
        field(&mut lines, "Ask:", std::slice::from_ref(&self.ask));
        field(&mut lines, "Done:", &self.done);
        field(&mut lines, "Proof:", &self.proof);
        field(&mut lines, "Risks:", &self.risks);
        field(&mut lines, "Next:", std::slice::from_ref(&self.next));
        f.write_str(&lines.join("\n"))
    }
}

fn field(lines: &mut Vec<String>, label: &str, items: &[String]) {
    const WIDTH: usize = 9;
    let items: Vec<String> = items.iter().map(|s| one_line(s)).filter(|s| !s.is_empty()).collect();
    match items.as_slice() {
        [] => lines.push(format!("{label:<WIDTH$}none")),
        [only] => lines.push(format!("{label:<WIDTH$}{only}")),
        many => {
            for (i, item) in many.iter().enumerate() {
                let lead = if i == 0 { label } else { "" };
                lines.push(format!("{lead:<WIDTH$}- {item}"));
            }
        }
    }
}

fn one_line(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Why a run stopped to ask. Machine-readable twin of the `BLOCKED` line.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum EscalationTrigger {
    AmbiguousRequirements,
    FailingBaseline,
    SensitiveChange { areas: Vec<SensitiveArea>, modules: usize },
    BudgetOverrun { limit: BudgetLimit },
    OutOfContract { capability: Capability },
    MissingAccess,
    Other,
}

/// `BLOCKED · <reason> · <what I need> · <what I tried> · <safest next step>`
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Escalation {
    pub reason: String,
    pub need: String,
    pub tried: String,
    pub safest_next: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub trigger: Option<EscalationTrigger>,
}

impl Escalation {
    pub fn new(
        reason: impl Into<String>,
        need: impl Into<String>,
        tried: impl Into<String>,
        safest_next: impl Into<String>,
    ) -> Self {
        Self {
            reason: reason.into(),
            need: need.into(),
            tried: tried.into(),
            safest_next: safest_next.into(),
            trigger: None,
        }
    }

    #[must_use]
    pub fn with_trigger(mut self, trigger: EscalationTrigger) -> Self {
        self.trigger = Some(trigger);
        self
    }

    pub fn from_change_risk(risk: &ChangeRisk) -> Self {
        Self::new(
            format!("change needs human review: {}", risk.reasons().join("; ")),
            "explicit approval for these paths (--allow-sensitive)",
            "assessed the worktree diff against the escalation rules",
            "review the worktree diff, then re-run with approval or narrow the task",
        )
        .with_trigger(EscalationTrigger::SensitiveChange {
            areas: risk.areas.keys().copied().collect(),
            modules: risk.modules.len(),
        })
    }
}

impl fmt::Display for Escalation {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "BLOCKED · {} · {} · {} · {}",
            one_line(&self.reason),
            one_line(&self.need),
            one_line(&self.tried),
            one_line(&self.safest_next)
        )
    }
}

str_enum! {
    pub enum TerminatorStatus {
        Success => "success",
        Blocked => "blocked",
        Failed => "failed",
    }
}

/// `RONIN_DONE · run_id=<id> · mode=<mode> · status=<…> · artifacts=<n> · drafts=<n>`
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunTerminator {
    pub run_id: RunId,
    pub mode: ModeKind,
    pub status: TerminatorStatus,
    pub artifacts: u32,
    pub drafts: u32,
}

impl RunTerminator {
    pub const MARKER: &'static str = "RONIN_DONE";

    /// Parses the terminator from a whole transcript. It must be the last non-empty line:
    /// anything after it means the producer kept talking, which the contract treats as a bug.
    pub fn from_output(text: &str) -> Result<Self> {
        let last = text.lines().map(str::trim).rfind(|l| !l.is_empty()).unwrap_or("");
        match last.parse() {
            Ok(t) => Ok(t),
            Err(_) if text.contains(Self::MARKER) => {
                Err(RoninError::invalid_input("output continues after the RONIN_DONE line"))
            }
            Err(e) => Err(e),
        }
    }
}

impl fmt::Display for RunTerminator {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{} · run_id={} · mode={} · status={} · artifacts={} · drafts={}",
            Self::MARKER,
            self.run_id,
            self.mode,
            self.status,
            self.artifacts,
            self.drafts
        )
    }
}

impl FromStr for RunTerminator {
    type Err = RoninError;

    fn from_str(line: &str) -> Result<Self> {
        let bad = |why: &str| RoninError::invalid_input(format!("invalid terminator ({why}): `{}`", line.trim()));
        let mut parts = line.trim().split('·').map(str::trim);
        if parts.next() != Some(Self::MARKER) {
            return Err(bad("missing RONIN_DONE"));
        }
        let (mut run_id, mut mode, mut status, mut artifacts, mut drafts) = (None, None, None, None, None);
        for part in parts {
            let (key, value) = part.split_once('=').ok_or_else(|| bad("field without `=`"))?;
            let value = value.trim();
            match key.trim() {
                "run_id" => run_id = Some(value.parse::<RunId>()?),
                "mode" => mode = Some(value.parse::<ModeKind>()?),
                "status" => status = Some(value.parse::<TerminatorStatus>()?),
                "artifacts" => artifacts = Some(value.parse::<u32>().map_err(|_| bad("artifacts"))?),
                "drafts" => drafts = Some(value.parse::<u32>().map_err(|_| bad("drafts"))?),
                other => return Err(bad(&format!("unknown field `{other}`"))),
            }
        }
        Ok(Self {
            run_id: run_id.ok_or_else(|| bad("run_id"))?,
            mode: mode.ok_or_else(|| bad("mode"))?,
            status: status.ok_or_else(|| bad("status"))?,
            artifacts: artifacts.ok_or_else(|| bad("artifacts"))?,
            drafts: drafts.ok_or_else(|| bad("drafts"))?,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn status_card_layout() {
        let card = StatusCard {
            ask: "Status of PROJ-42?".into(),
            done: vec!["Read PR #17".into(), "Checked CI".into()],
            proof: vec!["https://github.com/acme/api/pull/17".into()],
            risks: vec![],
            next: "Review   the\nPR".into(),
        };
        let expected = "\
Ask:     Status of PROJ-42?
Done:    - Read PR #17
         - Checked CI
Proof:   https://github.com/acme/api/pull/17
Risks:   none
Next:    Review the PR";
        assert_eq!(card.to_string(), expected);
    }

    #[test]
    fn escalation_is_one_line() {
        let e = Escalation::new(
            "acceptance criteria\ncontradict",
            "a decision",
            "read the ticket",
            "ask the PM",
        );
        assert_eq!(
            e.to_string(),
            "BLOCKED · acceptance criteria contradict · a decision · read the ticket · ask the PM"
        );
    }

    #[test]
    fn terminator_round_trips() {
        let t = RunTerminator {
            run_id: RunId::new(),
            mode: ModeKind::StatusReporter,
            status: TerminatorStatus::Success,
            artifacts: 2,
            drafts: 1,
        };
        let line = t.to_string();
        assert_eq!(line.parse::<RunTerminator>().unwrap(), t);
        assert_eq!(RunTerminator::from_output(&format!("work...\n{line}\n\n")).unwrap(), t);
        assert!(RunTerminator::from_output(&format!("{line}\nP.S. one more thing")).is_err());
        assert!(RunTerminator::from_output("no terminator").is_err());
    }
}
