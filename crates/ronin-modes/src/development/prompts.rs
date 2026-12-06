//! What the model sees in each phase, and the JSON it must answer with.

use ronin_core::memory::RecallHit;
use ronin_core::mode::ModeKind;
use ronin_core::task::Task;
use ronin_core::traits::llm::{ChatMessage, ChatRequest, ResponseFormat};
use ronin_core::traits::workspace::SearchHit;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::edits::Edit;
use super::project::ProjectCommands;
use crate::instructions::{self, InstructionFile};
use crate::util::truncate;

pub const MAX_STEPS: usize = 7;

const RULES: &str = "Rules:
- Smallest possible diff. Match the repository's existing style and conventions. Comments explain why, never what.
- Do not refactor unrelated code. Do not touch database migrations, auth, payments, CI secrets or public API \
contracts unless the ticket explicitly asks.
- No new dependencies unless the repository already trends that way.
- Never guess past a real ambiguity: ask instead.
- If you disagree with the ticket's approach, implement the safest version and say so in `disagreement`.
Reply with JSON only, matching the requested shape.";

/// The role line for each mode that changes the repository.
fn role(mode: ModeKind) -> &'static str {
    match mode {
        ModeKind::BugFix => {
            "You are Ronin, a senior software engineer, in BugFix mode: reproduce the bug with a regression test that \
             fails on the current code, then make the minimal fix that turns it green. Never clean up while you are \
             there."
        }
        ModeKind::Tester => {
            "You are Ronin, a senior software engineer, in Tester mode: add or augment tests for the ticket's area. \
             You may only change test files, fixtures and test helpers, never production code. When a test you \
             wrote shows that production code is wrong, do not weaken the test: report the bug."
        }
        ModeKind::Docs => {
            "You are Ronin, a senior software engineer, in Docs mode: update README, CHANGELOG, guides and ADRs so \
             they match the code. You may only change documentation files, never source code or tests. Describe \
             what the code does today; never document behaviour you cannot see in the files shown."
        }
        _ => {
            "You are Ronin, a senior software engineer, in Development mode: implement the ticket, add tests, and \
             nothing else."
        }
    }
}

pub fn system(mode: ModeKind) -> String {
    format!("{}\n{RULES}", role(mode))
}

/// What the plan must look like in each mode, on top of the common shape.
fn plan_rules(mode: ModeKind) -> &'static str {
    match mode {
        ModeKind::BugFix => {
            "\nBugFix plan: step 1 adds a regression test that reproduces the bug and FAILS on the current code (test \
             files only; it must compile). The following steps make the minimal fix. At least two steps. `commit` \
             type is fix."
        }
        ModeKind::Tester => {
            "\nTester plan: every step changes test files only (tests, fixtures, test helpers). Prefer the \
             repository's existing test layout and helpers. Cover the acceptance criteria and the edge cases a \
             reviewer would ask about. `commit` type is test."
        }
        ModeKind::Docs => {
            "\nDocs plan: every step changes documentation only (README, CHANGELOG, docs/, ADRs as \
             docs/adr/NNNN-title.md). Doc comments inside source files are code: leave them. Keep a CHANGELOG's \
             existing format. `commit` type is docs."
        }
        _ => "",
    }
}

/// What every phase knows about the task.
pub struct Brief<'a> {
    /// The mode doing the work: it picks the role, the plan rules and the edit rules.
    pub mode: ModeKind,
    pub task: &'a Task,
    pub ask: &'a str,
    pub memory: &'a [RecallHit],
    pub commands: &'a ProjectCommands,
    /// The repository's own instruction files for coding agents (`AGENTS.md`…).
    pub instructions: &'a [InstructionFile],
}

/// A file as shown to the model.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileView {
    pub path: String,
    pub content: String,
    /// Only the head was shown: whole-file replacement is refused for this file.
    pub truncated: bool,
}

impl Brief<'_> {
    fn render(&self) -> String {
        let mut out = self.context();
        let commands: Vec<String> = self.commands.full().iter().map(ToString::to_string).collect();
        if !commands.is_empty() {
            out.push_str(&format!(
                "\nVerification commands (Ronin runs these; you cannot run others): {}\n",
                commands.join("; ")
            ));
        }
        out
    }

    /// The ticket, prior work and the repository's conventions.
    fn context(&self) -> String {
        let t = self.task;
        let mut out = format!("Ticket {} ({}): {}\n", t.key(), t.kind, t.title);
        if self.ask != t.title {
            out.push_str(&format!("Request: {}\n", self.ask));
        }
        if !t.description.trim().is_empty() {
            out.push_str(&format!("\nDescription:\n{}\n", truncate(&t.description, 4_000)));
        }
        if !t.acceptance_criteria.is_empty() {
            out.push_str("\nAcceptance criteria:\n");
            for ac in &t.acceptance_criteria {
                out.push_str(&format!("- {ac}\n"));
            }
        }
        if !self.memory.is_empty() {
            out.push_str("\nRelated prior work (cite as M1, M2… in `memory_refs` when it shaped the plan):\n");
            for (i, hit) in self.memory.iter().enumerate() {
                out.push_str(&format!(
                    "[M{}] ({}) {}\n",
                    i + 1,
                    hit.record.kind,
                    truncate(&hit.record.text.replace('\n', " "), 400)
                ));
            }
        }
        out.push_str(&instructions::render(self.instructions));
        out
    }
}

fn request(mode: ModeKind, user: String, name: &str, schema: Value, max_tokens: u32) -> ChatRequest {
    ChatRequest::new(vec![ChatMessage::system(system(mode)), ChatMessage::user(user)])
        .with_temperature(0.1)
        .with_max_tokens(max_tokens)
        .with_response_format(ResponseFormat::JsonSchema {
            name: name.into(),
            schema,
        })
}

fn render_files(files: &[FileView]) -> String {
    let mut out = String::new();
    for f in files {
        let note = if f.truncated {
            " (truncated: edit with find/replace only)"
        } else {
            ""
        };
        out.push_str(&format!(
            "\n=== {}{note} ===\n{}\n=== end {} ===\n",
            f.path, f.content, f.path
        ));
    }
    out
}

// ---- recon --------------------------------------------------------------------------------

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Recon {
    pub files: Vec<String>,
    pub search: Vec<String>,
}

pub fn recon(brief: &Brief<'_>, tree: &[String], max_files: usize) -> ChatRequest {
    let user = format!(
        "{}\nRepository files:\n{}\n\nPhase: recon. Which existing files must you read to plan this change (at most \
         {max_files}, most relevant first)? Optionally give up to 4 literal search terms (identifiers, error \
         strings) to locate code.\nShape: {{\"files\": [\"path\"], \"search\": [\"term\"]}}",
        brief.render(),
        tree.join("\n")
    );
    let schema = json!({
        "type": "object", "additionalProperties": false, "required": ["files", "search"],
        "properties": {
            "files": { "type": "array", "items": { "type": "string" }, "maxItems": max_files },
            "search": { "type": "array", "items": { "type": "string" }, "maxItems": 4 }
        }
    });
    request(brief.mode, user, "recon", schema, 600)
}

// ---- plan ---------------------------------------------------------------------------------

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct PlanStep {
    pub title: String,
    pub files: Vec<String>,
    pub verification: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct CommitPlan {
    #[serde(rename = "type")]
    pub kind: String,
    pub scope: String,
    pub subject: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Plan {
    pub restatement: String,
    pub acceptance_criteria: Vec<String>,
    pub unknowns: Vec<String>,
    /// Non-empty: the ticket cannot be implemented without a human answer.
    pub blocking_question: String,
    pub steps: Vec<PlanStep>,
    pub commit: CommitPlan,
    pub risks: Vec<String>,
    pub memory_refs: Vec<String>,
    pub disagreement: String,
}

impl Plan {
    pub fn files(&self) -> Vec<String> {
        let mut files: Vec<String> = self.steps.iter().flat_map(|s| s.files.iter().cloned()).collect();
        files.sort();
        files.dedup();
        files
    }

    pub fn to_markdown(&self, key: &str) -> String {
        let mut out = format!(
            "# Plan for {key}\n\n{}\n\n## Acceptance criteria\n",
            self.restatement.trim()
        );
        for ac in &self.acceptance_criteria {
            out.push_str(&format!("- {ac}\n"));
        }
        if !self.unknowns.is_empty() {
            out.push_str("\n## Unknowns\n");
            for u in &self.unknowns {
                out.push_str(&format!("- {u}\n"));
            }
        }
        out.push_str("\n## Steps\n");
        for (i, s) in self.steps.iter().enumerate() {
            out.push_str(&format!(
                "{}. {} — files: {} — verify: {}\n",
                i + 1,
                s.title,
                s.files.join(", "),
                s.verification
            ));
        }
        if !self.memory_refs.is_empty() {
            out.push_str(&format!("\nPrior work cited: {}\n", self.memory_refs.join(", ")));
        }
        out
    }
}

pub fn plan(brief: &Brief<'_>, files: &[FileView], hits: &[SearchHit]) -> ChatRequest {
    let mut user = format!("{}\nFiles read:{}", brief.render(), render_files(files));
    if !hits.is_empty() {
        user.push_str("\nSearch hits:\n");
        for h in hits {
            user.push_str(&format!("{}:{}: {}\n", h.path, h.line, h.text));
        }
    }
    user.push_str(&format!(
        "\nPhase: plan. Restate the task in one sentence, list the acceptance criteria you will meet, list unknowns, \
         and give a numbered plan of at most {MAX_STEPS} steps, each with the files it changes (repo-relative) and \
         how it is verified. Include tests. If a real ambiguity blocks implementation, put the question in \
         `blocking_question` and leave `steps` empty. `commit` is a Conventional Commit (type feat/fix/test/docs/\
         refactor/chore, optional scope, imperative subject under 60 characters).{}",
        plan_rules(brief.mode)
    ));
    let strings = json!({ "type": "array", "items": { "type": "string" } });
    let schema = json!({
        "type": "object", "additionalProperties": false,
        "required": ["restatement", "acceptance_criteria", "unknowns", "blocking_question", "steps", "commit", "risks", "memory_refs", "disagreement"],
        "properties": {
            "restatement": { "type": "string" },
            "acceptance_criteria": strings,
            "unknowns": strings,
            "blocking_question": { "type": "string" },
            "steps": { "type": "array", "maxItems": MAX_STEPS, "items": {
                "type": "object", "additionalProperties": false, "required": ["title", "files", "verification"],
                "properties": { "title": { "type": "string" }, "files": strings, "verification": { "type": "string" } }
            }},
            "commit": { "type": "object", "additionalProperties": false, "required": ["type", "scope", "subject"],
                "properties": { "type": { "type": "string" }, "scope": { "type": "string" }, "subject": { "type": "string" } } },
            "risks": strings,
            "memory_refs": strings,
            "disagreement": { "type": "string" }
        }
    });
    request(brief.mode, user, "plan", schema, 2_000)
}

// ---- edits --------------------------------------------------------------------------------

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct EditReply {
    pub edits: Vec<Edit>,
    pub note: String,
    /// Tester only: non-empty when a test shows that production code is wrong. Tester may not
    /// fix it, so the run stops and hands the bug to a human (or a BugFix run).
    pub bug: String,
}

/// What a step must achieve beyond "the checks pass", per mode.
fn step_rules(mode: ModeKind, step: usize) -> &'static str {
    match (mode, step) {
        (ModeKind::BugFix, 0) => {
            "\nThis is the reproduction step: add the regression test only. It must compile and FAIL on the current \
             code, showing the bug. Do not fix anything yet. Leave `bug` empty."
        }
        (ModeKind::Tester, _) => {
            "\nOnly test files may change. If a correct test fails because production code is wrong, keep the test, \
             leave `edits` empty and describe the bug (where, what happens, what should happen) in `bug`. Otherwise \
             leave `bug` empty."
        }
        (ModeKind::Docs, _) => "\nOnly documentation files may change. Leave `bug` empty.",
        _ => " Leave `bug` empty.",
    }
}

pub fn edit(brief: &Brief<'_>, plan: &Plan, step: usize, files: &[FileView], feedback: &str) -> ChatRequest {
    let s = &plan.steps[step];
    let mut user = format!(
        "{}\nPlan: {}\nSteps:\n{}\n",
        brief.render(),
        plan.restatement,
        plan.steps
            .iter()
            .enumerate()
            .map(|(i, s)| format!("{}. {}", i + 1, s.title))
            .collect::<Vec<_>>()
            .join("\n")
    );
    user.push_str(&format!(
        "\nCurrent content of the files you may edit:{}",
        render_files(files)
    ));
    user.push_str(&format!(
        "\nPhase: edit. Implement step {} only: {} (files: {}).\nEach edit is either an exact search/replace on a \
         file shown above (`find` copied verbatim from its current content and unique in the file; `replace` the new \
         text) or a new file (`find` empty, `replace` the full content). You can only edit files shown above or \
         create new ones.{}",
        step + 1,
        s.title,
        s.files.join(", "),
        step_rules(brief.mode, step)
    ));
    if !feedback.trim().is_empty() {
        user.push_str(&format!("\n\nYour previous attempt failed. Fix this:\n{feedback}"));
    }
    let schema = json!({
        "type": "object", "additionalProperties": false, "required": ["edits", "note", "bug"],
        "properties": {
            "edits": { "type": "array", "items": {
                "type": "object", "additionalProperties": false, "required": ["path", "find", "replace"],
                "properties": { "path": { "type": "string" }, "find": { "type": "string" }, "replace": { "type": "string" } }
            }},
            "note": { "type": "string" },
            "bug": { "type": "string" }
        }
    });
    request(brief.mode, user, "edits", schema, 6_000)
}

/// The same request, once more, after an unreadable reply.
pub fn nudge(mut request: ChatRequest, reply: &str) -> ChatRequest {
    request.messages.push(ChatMessage::assistant(truncate(reply, 2_000)));
    request.messages.push(ChatMessage::user(
        "That reply was not a valid JSON object of the requested shape. Reply again with the JSON object only.",
    ));
    request
}

// ---- external coding agent ----------------------------------------------------------------

/// What one agent invocation is for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AgentPhase {
    /// BugFix, first: a regression test that fails on the current code, nothing else.
    Reproduce,
    /// The change itself (BugFix: the fix that turns the regression test green).
    Implement,
}

/// What the mode contract allows, in words an agent can act on.
fn agent_contract(mode: ModeKind) -> &'static str {
    match mode {
        ModeKind::Tester => {
            "Tester mode: you may change test files, fixtures and test helpers only, never production code. When a \
             test you write shows that production code is wrong, do not change production code and do not weaken \
             the test: finish and describe the bug in the report's `bug` field."
        }
        ModeKind::Docs => {
            "Docs mode: you may change documentation only (README, CHANGELOG, docs/, ADRs), never source code or \
             tests. Doc comments inside source files are code: leave them. Describe what the code does today."
        }
        ModeKind::BugFix => {
            "BugFix mode: reproduce the bug with a regression test that fails on the current code, then make the \
             minimal fix that turns it green. Never clean up while you are there; never weaken or delete the test."
        }
        _ => "Development mode: implement the ticket and its tests, and nothing else.",
    }
}

/// Appended to the agent's own system prompt.
pub fn agent_rules(mode: ModeKind) -> String {
    format!(
        "You are working for Ronin, an autonomous software engineer, inside a git worktree that Ronin prepared for \
         one ticket. After you finish, Ronin runs the project's verification itself, checks every changed file \
         against the mode contract, commits, pushes and opens a draft pull request.\n\
         {}\n\
         Rules:\n\
         - Never run git commit, git push, git checkout or git reset, never switch branches and never open pull \
         requests: Ronin does that.\n\
         - Smallest possible diff. Match the repository's existing style and conventions. Comments explain why, \
         never what.\n\
         - Do not refactor unrelated code. Do not touch database migrations, auth, payments, CI configuration or \
         secrets, or public API contracts unless the ticket explicitly asks: Ronin stops the run if you do.\n\
         - No new dependencies unless the repository already trends that way.\n\
         - Run the verification commands you are allowed to run before you finish; Ronin runs them again.\n\
         - If you disagree with the ticket's approach, implement the safest version and say so in `disagreement`.\n\
         - Finish with the final report: a summary of the change, a conventional commit (type, optional scope, \
         imperative subject under 60 characters), risks a reviewer should know about.",
        agent_contract(mode)
    )
}

/// The task text for one invocation; `feedback` is what Ronin found after the last attempt.
pub fn agent_task(brief: &Brief<'_>, phase: AgentPhase, reproduction: &str, feedback: &str) -> String {
    let mut out = brief.context();
    let commands: Vec<String> = brief.commands.full().iter().map(ToString::to_string).collect();
    if !commands.is_empty() {
        out.push_str(&format!(
            "\nVerification commands (you may run these; Ronin runs them again after you): {}\n",
            commands.join("; ")
        ));
    }
    out.push_str("\nYour task: ");
    out.push_str(match (brief.mode, phase) {
        (_, AgentPhase::Reproduce) => {
            "phase 1 of 2. Add a regression test that reproduces the bug and FAILS on the current code. Change test \
             files only: no production code in this phase. The test must compile and fail on an assertion; run the \
             tests to confirm it fails for the reported reason, then stop."
        }
        (ModeKind::BugFix, AgentPhase::Implement) => {
            "phase 2 of 2. The regression test fails on the current code as shown below. Make the minimal \
             production fix that turns it green without weakening it, and keep every other test passing."
        }
        (ModeKind::Tester, AgentPhase::Implement) => {
            "add or extend tests for the ticket's area, covering the acceptance criteria and the edge cases a \
             reviewer would ask about. Prefer the repository's existing test layout and helpers."
        }
        (ModeKind::Docs, AgentPhase::Implement) => {
            "update the documentation so it matches the code for this ticket. Keep a CHANGELOG's existing format."
        }
        _ => "implement the ticket, with tests, so that every verification command passes.",
    });
    out.push('\n');
    if !reproduction.trim().is_empty() {
        out.push_str(&format!(
            "\nThe failing regression test:\n{}\n",
            truncate(reproduction, 6_000)
        ));
    }
    if !feedback.trim().is_empty() {
        out.push_str(&format!(
            "\nRonin checked your previous attempt in this worktree and found this. Fix it, keeping what was right:\n{}\n",
            truncate(feedback, 8_000)
        ));
    }
    out
}

/// The final report every invocation returns. Shaped for strict structured outputs: every
/// property required, no extra properties, no length limits.
pub fn agent_report_schema() -> Value {
    json!({
        "type": "object",
        "additionalProperties": false,
        "required": ["summary", "commit", "risks", "bug", "memory_refs", "disagreement"],
        "properties": {
            "summary": { "type": "string", "description": "What changed and why, in one short paragraph." },
            "commit": {
                "type": "object",
                "additionalProperties": false,
                "required": ["type", "scope", "subject"],
                "properties": {
                    "type": { "type": "string", "enum": ["feat", "fix", "test", "docs", "refactor", "perf", "chore", "build", "style"] },
                    "scope": { "type": "string", "description": "Optional; empty for none." },
                    "subject": { "type": "string", "description": "Imperative, lower case, no trailing period." }
                }
            },
            "risks": { "type": "array", "items": { "type": "string" } },
            "bug": { "type": "string", "description": "Tester mode: the production bug a test exposed; otherwise empty." },
            "memory_refs": { "type": "array", "items": { "type": "string" }, "description": "M1, M2… for prior work that shaped the change." },
            "disagreement": { "type": "string", "description": "Empty unless you disagree with the ticket's approach." }
        }
    })
}

/// The agent's final report.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct AgentReport {
    pub summary: String,
    pub commit: CommitPlan,
    pub risks: Vec<String>,
    pub bug: String,
    pub memory_refs: Vec<String>,
    pub disagreement: String,
}
