//! Development: implement the ticket, add tests, open a draft PR. Never refactor unrelated code
//! or touch migrations without an explicit ask.
//!
//! The same loop runs BugFix, Tester and Docs ([`DevelopmentMode::bug_fix`], `tester`, `docs`).
//! Each runs under its own contract, which `RunContext` enforces on every file written (Tester
//! cannot touch production code, Docs cannot touch code or tests), with its own prompts and
//! commit type. BugFix adds a reproduction phase before step 1: a regression test that must fail
//! on the current code, or the run stops. Tester stops when a test it wrote exposes a real bug.
//!
//! The loop from the operating contract:
//!
//! 1. **Comprehend.** Preflight refuses tickets with no acceptance criteria and almost no
//!    description, before any tokens are spent.
//! 2. **Recon.** Prepare the task worktree, detect how the project verifies itself, run that
//!    baseline (failing baseline: escalate, never fix silently), recall prior work, and let the
//!    model pick the files to read.
//! 3. **Plan.** At most seven steps, each with files and a verification. A blocking question,
//!    an oversized plan, or planned files in a sensitive area (or across >3 modules) escalate
//!    before the first edit.
//! 4. **Execute.** One step at a time as exact search/replace edits on files the model was shown,
//!    then the smallest relevant check. A failing check is fed back, up to `max_fix_attempts`;
//!    still failing, the run stops with the worktree left for a human.
//! 5. **Verify.** The full suite plus linters, with the same bounded fix loop.
//! 6. **Package.** Conventional commit (the contract and escalation rules are enforced again on
//!    the real diff), push, draft PR with the structured body. Never ready for review.
//! 7. **Report.** Status card, test report, memory of the PR, and a draft to the reply target.
//!
//! Every model call, the commit, the push and the PR are idempotent steps, so a resumed run
//! picks up where it stopped without paying, committing or drafting twice.
//!
//! **Engines.** Steps 2–5 run on Ronin's built-in engine by default. With `engine` set to a
//! registered coding agent (`claude_code`), the agent makes the change instead, and Ronin keeps
//! the rest: the baseline, the reproduction gate for BugFix (test files only, must fail), the
//! mode contract and sensitive-area checks on the agent's real diff, the full verification with
//! its findings sent back to the agent (bounded), and packaging. Both engines get the
//! repository's own instruction files (`AGENTS.md`, `CLAUDE.md`, Copilot and Cursor rules).

pub mod edits;
pub mod project;
pub mod prompts;

use std::collections::{BTreeSet, HashMap, HashSet};

use async_trait::async_trait;
use ronin_core::artifact::{ArtifactContent, ArtifactKind};
use ronin_core::budget::Usd;
use ronin_core::context::{RunContext, StepStart, is_lockfile};
use ronin_core::hashing::sha256_hex;
use ronin_core::memory::{MemoryKind, MemoryRecord, MetadataFilter, RecallHit, RecallQuery};
use ronin_core::mode::{Capability, ModeKind};
use ronin_core::report::{Escalation, EscalationTrigger, StatusCard};
use ronin_core::safety::{ChangeRisk, FileClass};
use ronin_core::task::{Task, TaskKind};
use ronin_core::traits::agent::{AgentOutcome, AgentTask};
use ronin_core::traits::mode::{AgentMode, ModeOutcome};
use ronin_core::traits::scm::{
    CommitId, CommitSpec, CommitType, ConventionalCommit, DiffStat, PrBody, PrRequest, PullRequest, RunFooter,
    Verification, Worktree,
};
use ronin_core::traits::workspace::{CommandSpec, SearchHit};
use ronin_core::workspace::RelPath;
use ronin_core::{Result, RoninError};
use serde::{Deserialize, Serialize};

use crate::instructions;
use crate::util::{ask_json, check_reply_target, degradable, draft_card, truncate};
use edits::{Applied, Edit};
pub use project::ProjectCommands;
use project::{CheckRun, all_passed, first_failure, run_checks};
use prompts::{AgentPhase, AgentReport, Brief, EditReply, FileView, MAX_STEPS, Plan, PlanStep, Recon};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct DevelopmentConfig {
    /// Verification commands for the repository. Detected from the project when unset.
    pub commands: Option<ProjectCommands>,
    /// Extra attempts per step after a failed check, with the failure fed back.
    pub max_fix_attempts: u32,
    /// Paths listed for the model during recon.
    pub tree_limit: usize,
    pub max_read_files: usize,
    /// Per file; longer files are shown truncated and can only be edited by search/replace.
    pub max_file_chars: usize,
    /// All file content in one prompt.
    pub max_prompt_file_chars: usize,
    pub memory_k: usize,
    /// Who makes the change: unset or `builtin` for Ronin's own engine, or the name of a
    /// registered coding agent (`claude_code`). Ronin verifies, checks and packages either way.
    pub engine: Option<String>,
}

impl Default for DevelopmentConfig {
    fn default() -> Self {
        Self {
            commands: None,
            max_fix_attempts: 2,
            tree_limit: 400,
            max_read_files: 12,
            max_file_chars: 20_000,
            max_prompt_file_chars: 60_000,
            memory_k: 8,
            engine: None,
        }
    }
}

/// The loop that changes a repository. Development, BugFix, Tester and Docs share it: each runs
/// under its own mode contract (enforced by `RunContext` on every file it writes) with its own
/// prompts, commit type and extra rules (BugFix reproduces first, Tester stops on a real bug).
#[derive(Debug, Clone)]
pub struct DevelopmentMode {
    config: DevelopmentConfig,
    kind: ModeKind,
}

impl Default for DevelopmentMode {
    fn default() -> Self {
        Self {
            config: DevelopmentConfig::default(),
            kind: ModeKind::Development,
        }
    }
}

impl DevelopmentMode {
    pub fn new() -> Self {
        Self::default()
    }

    /// Reproduce with a failing regression test, then the minimal fix.
    pub fn bug_fix() -> Self {
        Self::for_kind(ModeKind::BugFix)
    }

    /// Tests only; a test that exposes a production bug stops the run.
    pub fn tester() -> Self {
        Self::for_kind(ModeKind::Tester)
    }

    /// Documentation only.
    pub fn docs() -> Self {
        Self::for_kind(ModeKind::Docs)
    }

    /// `None` for a mode that does not change the repository.
    pub fn try_for(kind: ModeKind) -> Option<Self> {
        matches!(
            kind,
            ModeKind::Development | ModeKind::BugFix | ModeKind::Tester | ModeKind::Docs
        )
        .then(|| Self::for_kind(kind))
    }

    fn for_kind(kind: ModeKind) -> Self {
        Self {
            config: DevelopmentConfig::default(),
            kind,
        }
    }

    #[must_use]
    pub fn with_config(mut self, config: DevelopmentConfig) -> Self {
        self.config = config;
        self
    }

    #[must_use]
    pub fn with_commands(mut self, commands: ProjectCommands) -> Self {
        self.config.commands = Some(commands);
        self
    }

    /// Hands the change to a registered coding agent (`claude_code`); `builtin` is Ronin's own.
    #[must_use]
    pub fn with_engine(mut self, engine: impl Into<String>) -> Self {
        self.config.engine = Some(engine.into());
        self
    }

    /// The coding agent making the change, `None` for the built-in engine.
    fn agent(&self) -> Option<&str> {
        self.config
            .engine
            .as_deref()
            .map(str::trim)
            .filter(|e| !e.is_empty() && *e != "builtin")
    }
}

/// What happened so far, so a blocked run still reports what it did and saw.
#[derive(Debug, Default)]
struct Journal {
    done: Vec<String>,
    proof: Vec<String>,
    risks: Vec<String>,
    checks: Vec<CheckRun>,
}

/// Per-run working state.
struct Session<'a> {
    config: &'a DevelopmentConfig,
    mode: ModeKind,
    worktree: Worktree,
    commands: ProjectCommands,
    /// Path → sha256 of the content the model was last shown (or that Ronin wrote): the model
    /// may only edit a file whose current content it has seen.
    shown: HashMap<String, String>,
    truncated: HashSet<String>,
    /// Files the model tried to edit without having seen them: shown on the next attempt.
    wanted: BTreeSet<String>,
    changed: BTreeSet<String>,
}

fn escalate(
    reason: impl Into<String>,
    need: impl Into<String>,
    tried: impl Into<String>,
    next: impl Into<String>,
    trigger: EscalationTrigger,
) -> RoninError {
    RoninError::escalation(Escalation::new(reason, need, tried, next).with_trigger(trigger))
}

impl Session<'_> {
    /// Reads `path` for the model, recording what it was shown.
    async fn view(&mut self, ctx: &mut RunContext, path: &str) -> Result<Option<FileView>> {
        let Ok(rel) = RelPath::new(path) else { return Ok(None) };
        let path = rel.to_string();
        let content = match ctx.read_file(&self.worktree, &path).await {
            Ok(Some(content)) => content,
            Ok(None) => return Ok(None),
            Err(e) if degradable(&e) => {
                tracing::debug!(%path, error = %e, "not shown to the model");
                return Ok(None);
            }
            Err(e) => return Err(e),
        };
        self.shown.insert(path.clone(), sha256_hex(&content));
        let truncated = content.chars().count() > self.config.max_file_chars;
        if truncated {
            self.truncated.insert(path.clone());
        } else {
            self.truncated.remove(&path);
        }
        let content = if truncated {
            truncate(&content, self.config.max_file_chars)
        } else {
            content
        };
        Ok(Some(FileView {
            path,
            content,
            truncated,
        }))
    }

    async fn views(&mut self, ctx: &mut RunContext, paths: impl IntoIterator<Item = String>) -> Result<Vec<FileView>> {
        let mut seen = HashSet::new();
        let mut budget = self.config.max_prompt_file_chars;
        let mut out = Vec::new();
        for path in paths {
            if !seen.insert(path.clone()) {
                continue;
            }
            if let Some(view) = self.view(ctx, &path).await? {
                let size = view.content.chars().count();
                if size > budget {
                    tracing::debug!(path = %view.path, "prompt file budget exhausted");
                    continue;
                }
                budget -= size;
                out.push(view);
            }
        }
        Ok(out)
    }

    /// Applies the model's edits. Returns feedback for every edit that could not be applied;
    /// escalations (a sensitive path) stop the run.
    async fn apply(&mut self, ctx: &mut RunContext, edits: &[Edit]) -> Result<Vec<String>> {
        let mut errors = Vec::new();
        for edit in edits {
            let path = match RelPath::new(&edit.path) {
                Ok(rel) => rel.to_string(),
                Err(e) => {
                    errors.push(format!("`{}`: {e}", edit.path));
                    continue;
                }
            };
            let current = match ctx.read_file(&self.worktree, &path).await {
                Ok(current) => current,
                Err(e) if degradable(&e) => {
                    errors.push(format!("`{path}`: {e}"));
                    continue;
                }
                Err(e) => return Err(e),
            };
            if let Some(current) = &current {
                if self.shown.get(&path) != Some(&sha256_hex(current)) {
                    self.wanted.insert(path.clone());
                    errors.push(format!(
                        "you have not seen the current `{path}`; it is shown now, edit it from that"
                    ));
                    continue;
                }
                if edit.is_whole_file() && self.truncated.contains(&path) {
                    errors.push(format!(
                        "`{path}` was shown truncated; edit it with find/replace, not a whole-file rewrite"
                    ));
                    continue;
                }
            }
            let new = match edits::apply(current.as_deref(), edit) {
                Ok(Applied::Changed(new)) => new,
                Ok(Applied::AlreadyApplied) => continue,
                Err(feedback) => {
                    errors.push(feedback);
                    continue;
                }
            };
            match ctx.write_file(&self.worktree, &path, &new).await {
                Ok(()) => {
                    self.shown.insert(path.clone(), sha256_hex(&new));
                    self.changed.insert(path);
                }
                Err(
                    e @ (RoninError::PolicyDenied(_)
                    | RoninError::CapabilityDenied { .. }
                    | RoninError::InvalidInput(_)),
                ) => {
                    errors.push(format!("`{path}`: {e}"));
                }
                Err(e) => return Err(e),
            }
        }
        Ok(errors)
    }
}

fn feedback(errors: &[String], checks: &[CheckRun]) -> String {
    let mut out = String::new();
    for e in errors {
        out.push_str(&format!("- {e}\n"));
    }
    if let Some(failed) = first_failure(checks) {
        out.push_str(&format!("`{}` failed:\n{}\n", failed.command, failed.output.trim()));
    }
    out
}

/// One plan step: edit, check, feed failures back; bounded.
async fn implement(
    ctx: &mut RunContext,
    session: &mut Session<'_>,
    brief: &Brief<'_>,
    plan: &Plan,
    index: usize,
    checks: &[CommandSpec],
    initial_feedback: String,
) -> Result<Vec<CheckRun>> {
    let attempts = 1 + session.config.max_fix_attempts;
    let mut notes = initial_feedback;
    let mut last = Vec::new();
    for attempt in 0..attempts {
        let wanted: Vec<String> = session.wanted.iter().cloned().collect();
        let paths: Vec<String> = plan.steps[index]
            .files
            .iter()
            .cloned()
            .chain(session.changed.iter().cloned())
            .chain(wanted)
            .collect();
        let files = session.views(ctx, paths).await?;
        session.wanted.clear();
        let reply: EditReply = ask_json(
            ctx,
            &format!("edit:{index}:{attempt}"),
            prompts::edit(brief, plan, index, &files, &notes),
        )
        .await?;
        if session.mode == ModeKind::Tester && !reply.bug.trim().is_empty() {
            return Err(bug_found(ctx, session, reply.bug.trim()).await?);
        }
        let errors = session.apply(ctx, &reply.edits).await?;
        last = run_checks(ctx, &session.worktree, checks).await?;
        if errors.is_empty() && all_passed(&last) {
            return Ok(last);
        }
        notes = feedback(&errors, &last);
        tracing::info!(
            step = index + 1,
            attempt = attempt + 1,
            "step check failed; retrying with feedback"
        );
    }
    let step = &plan.steps[index];
    let failure = first_failure(&last).map_or_else(
        || "edits could not be applied".to_string(),
        |f| format!("`{}` fails", f.command),
    );
    let report = format!("{}\n\n{}", step.title, notes);
    ctx.emit_artifact(
        ArtifactKind::TestReport,
        format!("step-{}-failure.txt", index + 1),
        ArtifactContent::Text { body: report },
    )
    .await?;
    Err(escalate(
        format!(
            "step {} ({}) still fails after {attempts} attempt(s): {failure}",
            index + 1,
            step.title
        ),
        format!("a human look at the worktree on branch {}", session.worktree.branch),
        format!("{attempts} edit attempt(s) with the failing output fed back each time"),
        "inspect the worktree, fix it by hand or narrow the ticket, then re-queue",
        EscalationTrigger::Other,
    ))
}

/// BugFix needs the reproduction as its own first step. A one-step plan is split: its test files
/// become the reproduction, the rest the fix.
fn split_reproduction(plan: &mut Plan) {
    if plan.steps.len() >= 2 {
        return;
    }
    let Some(only) = plan.steps.first_mut() else { return };
    let (tests, code): (Vec<String>, Vec<String>) = only
        .files
        .iter()
        .cloned()
        .partition(|f| FileClass::of(f) == FileClass::Test);
    only.files = code;
    plan.steps.insert(
        0,
        PlanStep {
            title: "Add a regression test that reproduces the bug".into(),
            files: tests,
            verification: "the new test fails on the current code".into(),
        },
    );
}

/// Output that means the test never ran (it does not compile or load), not that it failed.
fn looks_like_build_error(output: &str) -> bool {
    const MARKERS: &[&str] = &[
        "error[E",
        "error: could not compile",
        "SyntaxError",
        "ModuleNotFoundError",
        "ImportError",
        "Cannot find module",
        "cannot find symbol",
        "COMPILATION ERROR",
        "error TS",
        "[build failed]",
        "undefined: ",
    ];
    MARKERS.iter().any(|m| output.contains(m))
}

/// The reproduction step: test-only edits, then the tests must fail (and not by failing to
/// build). Returns the failing check, which proves the bug exists.
async fn reproduce(
    ctx: &mut RunContext,
    session: &mut Session<'_>,
    brief: &Brief<'_>,
    plan: &Plan,
) -> Result<CheckRun> {
    let tests = reproduction_checks(&session.commands);
    let attempts = 1 + session.config.max_fix_attempts;
    let mut notes = String::new();
    for attempt in 0..attempts {
        let wanted: Vec<String> = session.wanted.iter().cloned().collect();
        let paths: Vec<String> = plan.steps[0]
            .files
            .iter()
            .cloned()
            .chain(session.changed.iter().cloned())
            .chain(wanted)
            .collect();
        let files = session.views(ctx, paths).await?;
        session.wanted.clear();
        let reply: EditReply = ask_json(
            ctx,
            &format!("reproduce:{attempt}"),
            prompts::edit(brief, plan, 0, &files, &notes),
        )
        .await?;
        // Production code stays untouched until the bug is shown on it.
        let (tests_only, refused): (Vec<Edit>, Vec<Edit>) = reply
            .edits
            .into_iter()
            .partition(|e| FileClass::of(&e.path) == FileClass::Test);
        let mut errors: Vec<String> = refused
            .iter()
            .map(|e| {
                format!(
                    "`{}` is not a test file; the reproduction step may only add or change tests",
                    e.path
                )
            })
            .collect();
        if tests_only.is_empty() && errors.is_empty() {
            errors.push("no edits: add the regression test".into());
        }
        errors.extend(session.apply(ctx, &tests_only).await?);
        let runs = run_checks(ctx, &session.worktree, &tests).await?;
        match judge_reproduction(&errors, &runs) {
            Ok(failing) => return Ok(failing),
            Err(why) => notes = why,
        }
        tracing::info!(
            attempt = attempt + 1,
            "reproduction not shown yet; retrying with feedback"
        );
    }
    Err(unreproduced(attempts))
}

/// The tests a reproduction must fail.
fn reproduction_checks(commands: &ProjectCommands) -> Vec<CommandSpec> {
    if commands.test.is_empty() {
        commands.full()
    } else {
        commands.test.clone()
    }
}

/// A reproduction counts when nothing was refused and the tests fail on an assertion (not by
/// failing to build). Otherwise: what to tell the next attempt.
fn judge_reproduction(errors: &[String], runs: &[CheckRun]) -> std::result::Result<CheckRun, String> {
    match first_failure(runs) {
        Some(failed) if errors.is_empty() && !looks_like_build_error(&failed.output) => Ok(failed.clone()),
        Some(_) if errors.is_empty() => Err(feedback(
            &["the test does not build or load; it must compile and fail on an assertion".into()],
            runs,
        )),
        None if errors.is_empty() => Err(
            "the regression test passes on the current code, so it does not reproduce the bug. Make it exercise the \
             reported behaviour so it fails now."
                .into(),
        ),
        _ => Err(feedback(errors, runs)),
    }
}

fn unreproduced(attempts: u32) -> RoninError {
    escalate(
        format!("could not reproduce the bug with a failing test in {attempts} attempt(s)"),
        "steps to reproduce on the ticket: the input, what happens, and what should happen",
        format!("{attempts} attempt(s) at a regression test, run against the current code each time"),
        "add reproduction steps (or a failing test) to the ticket and re-queue; nothing was committed",
        EscalationTrigger::AmbiguousRequirements,
    )
}

/// One agent invocation as an idempotent step: a resumed run replays it instead of paying again.
async fn agent_step(
    ctx: &mut RunContext,
    session: &Session<'_>,
    agent: &str,
    label: &str,
    prompt: String,
    journal: &mut Journal,
) -> Result<AgentOutcome> {
    let mut allowed = session.commands.full();
    for command in session.commands.test.iter().chain(&session.commands.coverage) {
        if !allowed.contains(command) {
            allowed.push(command.clone());
        }
    }
    let task = AgentTask {
        prompt,
        rules: prompts::agent_rules(session.mode),
        report_schema: prompts::agent_report_schema(),
        allowed_commands: allowed,
        max_turns: 0,
        max_cost: Usd::ZERO,
        model: None,
    };
    let name = format!("agent:{label}");
    let outcome: AgentOutcome = match ctx
        .begin_step::<AgentOutcome, _>(&name, &sha256_hex(&task.prompt))
        .await?
    {
        StepStart::Replay(outcome) => outcome,
        StepStart::Run(ticket) => {
            let worktree = session.worktree.clone();
            let result = ctx.run_agent(&worktree, agent, task).await;
            ctx.finish_step(ticket, result).await?
        }
    };
    let model = if outcome.model.is_empty() {
        String::new()
    } else {
        format!(", {}", outcome.model)
    };
    journal.proof.push(format!(
        "{agent} {label}: `{}`, {} turn(s), {}{model}",
        outcome.end, outcome.turns, outcome.cost
    ));
    if !outcome.denied.is_empty() {
        journal.risks.push(format!(
            "{agent} was refused {} tool call(s) outside its permissions, e.g. {}",
            outcome.denied.len(),
            truncate(&outcome.denied[0], 160)
        ));
    }
    let mut body = format!(
        "# {agent}: {label}\n\nEnded `{}` after {} turn(s), {}{model}.\n\n## Final message\n\n{}\n",
        outcome.end, outcome.turns, outcome.cost, outcome.result
    );
    if let Some(report) = &outcome.report {
        body.push_str(&format!(
            "\n## Report\n\n```json\n{}\n```\n",
            serde_json::to_string_pretty(report).unwrap_or_default()
        ));
    }
    if !outcome.denied.is_empty() {
        body.push_str("\n## Refused tool calls\n\n");
        for d in &outcome.denied {
            body.push_str(&format!("- {d}\n"));
        }
    }
    ctx.emit_artifact(
        ArtifactKind::RunLog,
        format!("agent-{label}.md"),
        ArtifactContent::Text { body },
    )
    .await?;
    Ok(outcome)
}

/// BugFix with an agent: the same gate as the built-in engine. The agent may change test files
/// only, and the tests must then fail on an assertion, or the run stops before any fix.
async fn reproduce_with_agent(
    ctx: &mut RunContext,
    session: &mut Session<'_>,
    brief: &Brief<'_>,
    agent: &str,
    journal: &mut Journal,
) -> Result<CheckRun> {
    let tests = reproduction_checks(&session.commands);
    let attempts = 1 + session.config.max_fix_attempts;
    let mut notes = String::new();
    for attempt in 0..attempts {
        let prompt = prompts::agent_task(brief, AgentPhase::Reproduce, "", &notes);
        agent_step(ctx, session, agent, &format!("reproduce-{attempt}"), prompt, journal).await?;
        let diff = ctx.diff(&session.worktree).await?;
        session.changed = diff.paths().map(str::to_string).collect();
        ctx.review_changes(&diff).await?;
        let mut errors: Vec<String> = diff
            .paths()
            .filter(|p| FileClass::of(p) != FileClass::Test && !is_lockfile(p))
            .map(|p| {
                format!("`{p}` is not a test file; the reproduction phase may only add or change tests: restore it")
            })
            .collect();
        if !diff.paths().any(|p| FileClass::of(p) == FileClass::Test) {
            errors.push("no regression test was added".into());
        }
        let runs = run_checks(ctx, &session.worktree, &tests).await?;
        match judge_reproduction(&errors, &runs) {
            Ok(failing) => return Ok(failing),
            Err(why) => notes = why,
        }
        tracing::info!(attempt = attempt + 1, %agent, "reproduction not shown yet; sending findings back");
    }
    Err(unreproduced(attempts))
}

/// Tester found that production code is wrong. It may not fix it: stop with the evidence.
async fn bug_found(ctx: &mut RunContext, session: &Session<'_>, bug: &str) -> Result<RoninError> {
    let bug = ctx.redact(bug);
    ctx.emit_artifact(
        ArtifactKind::TestReport,
        "bug-found.md",
        ArtifactContent::Text {
            body: format!(
                "# Bug found while writing tests for {}\n\n{bug}\n\nTests so far are uncommitted in the worktree on \
                 branch `{}`: {}\n",
                ctx.task().key(),
                session.worktree.branch,
                session.changed.iter().cloned().collect::<Vec<_>>().join(", ")
            ),
        },
    )
    .await?;
    Ok(escalate(
        format!("a test shows a production bug: {}", truncate(&bug, 300)),
        "a decision: fix it (re-queue as bug_fix with this finding) or confirm the behaviour is intended",
        "wrote tests for the ticket; Tester may not change production code",
        format!(
            "run `ronin run {} --mode bug_fix` with this finding; the tests so far are uncommitted in the worktree on branch {}",
            ctx.task().key(),
            session.worktree.branch
        ),
        EscalationTrigger::OutOfContract {
            capability: Capability::WriteCode,
        },
    ))
}

fn commit_message(mode: ModeKind, plan: &Plan, task: &Task) -> ConventionalCommit {
    let fallback_kind = if task.kind == TaskKind::Bug {
        CommitType::Fix
    } else {
        CommitType::Feat
    };
    // The narrower modes have one honest commit type, whatever the model proposed.
    let kind = match mode {
        ModeKind::BugFix => CommitType::Fix,
        ModeKind::Tester => CommitType::Test,
        ModeKind::Docs => CommitType::Docs,
        _ => plan.commit.kind.parse::<CommitType>().unwrap_or(fallback_kind),
    };
    let clean = |s: &str| {
        s.split_whitespace()
            .collect::<Vec<_>>()
            .join(" ")
            .trim_end_matches('.')
            .to_string()
    };
    let mut subject = clean(&plan.commit.subject);
    if subject.is_empty() {
        subject = clean(&task.title).to_lowercase();
    }
    let scope = plan.commit.scope.trim();
    let scope_ok = !scope.is_empty() && scope.chars().all(|c| c.is_ascii_alphanumeric() || "-_/.".contains(c));
    let mut message = ConventionalCommit::new(kind, subject.clone());
    if scope_ok {
        message = message.with_scope(scope);
    }
    if message.validate().is_err() {
        // Too long with the scope: drop it, then trim the subject to fit.
        let room = ConventionalCommit::MAX_HEADER_LEN.saturating_sub(kind.as_str().len() + 2);
        let cut: String = subject.chars().take(room).collect();
        message = ConventionalCommit::new(kind, clean(&cut));
    }
    if !plan.restatement.trim().is_empty() {
        message = message.with_body(plan.restatement.trim());
    }
    message
}

fn pr_body(task: &Task, plan: &Plan, diff: &DiffStat, verification: &[CheckRun], footer: RunFooter) -> PrBody {
    let link = task
        .external
        .url
        .as_deref()
        .map_or_else(|| task.key().to_string(), |u| format!("[{}]({u})", task.key()));
    let mut why = format!("{link}: {}", task.title);
    let criteria = if plan.acceptance_criteria.is_empty() {
        &task.acceptance_criteria
    } else {
        &plan.acceptance_criteria
    };
    if !criteria.is_empty() {
        why.push_str("\n\nAcceptance criteria addressed:");
        for ac in criteria {
            why.push_str(&format!("\n- {ac}"));
        }
    }
    let mut how: Vec<String> = diff
        .files
        .iter()
        .map(|f| format!("`{}` ({}, +{}/-{})", f.path, f.kind, f.insertions, f.deletions))
        .collect();
    how.extend(
        plan.steps
            .iter()
            .enumerate()
            .map(|(i, s)| format!("Step {}: {}", i + 1, s.title)),
    );
    let mut risks = if plan.risks.is_empty() {
        "No specific risks identified.".to_string()
    } else {
        plan.risks.join("\n")
    };
    risks.push_str("\n\nRollback: close this draft PR, or `git revert` its commit once merged.");
    PrBody {
        what: plan.restatement.clone(),
        why,
        how,
        verification: verification
            .iter()
            .map(|c| Verification {
                check: c.label(),
                passed: Some(c.passed),
                summary: c.summary.clone(),
            })
            .collect(),
        risks,
        disagreement: Some(plan.disagreement.trim().to_string()).filter(|d| !d.is_empty()),
        run: Some(footer),
    }
}

impl DevelopmentMode {
    async fn develop(&self, ctx: &mut RunContext, journal: &mut Journal) -> Result<ModeOutcome> {
        let task = ctx.task().clone();
        let ask = ask_of(ctx);
        let worktree = ctx.prepare_worktree().await?;
        journal
            .done
            .push(format!("Prepared worktree on branch `{}`", worktree.branch));
        let tree = ctx.list_files(&worktree, self.config.tree_limit).await?;

        // How this project proves a change works.
        let (commands, source) = match &self.config.commands {
            Some(commands) if !commands.is_empty() => (commands.clone(), "configuration".to_string()),
            _ => project::detect(ctx, &worktree, &tree).await?.ok_or_else(|| {
                escalate(
                    "no way to verify a change in this repository",
                    "test/check commands for this repo in config.toml",
                    "looked for Cargo, npm scripts, Go, pytest, Gradle, Maven and Make conventions",
                    "configure the commands and re-queue",
                    EscalationTrigger::MissingAccess,
                )
            })?,
        };
        journal.proof.push(format!("verification commands from {source}"));

        // Baseline: a red main branch is reported, not silently fixed. Only a green baseline is
        // recorded as a completed step, so a re-queue after someone fixes main runs it again.
        let mut session = Session {
            config: &self.config,
            mode: self.kind,
            worktree: worktree.clone(),
            commands,
            shown: HashMap::new(),
            truncated: HashSet::new(),
            wanted: BTreeSet::new(),
            changed: BTreeSet::new(),
        };
        let full = session.commands.full();
        let baseline = match ctx
            .begin_step::<Vec<CheckRun>, _>("baseline", &(&full, &worktree.base))
            .await?
        {
            StepStart::Replay(runs) => runs,
            StepStart::Run(ticket) => {
                let runs = run_checks(ctx, &worktree, &full).await;
                match runs {
                    Ok(runs) if all_passed(&runs) => ctx.finish_step(ticket, Ok(runs)).await?,
                    Ok(runs) => {
                        let failed = first_failure(&runs).cloned().expect("a failed run");
                        let _ = ctx
                            .finish_step::<Vec<CheckRun>>(
                                ticket,
                                Err(RoninError::Other(format!("baseline: {} failed", failed.command))),
                            )
                            .await;
                        ctx.emit_artifact(
                            ArtifactKind::TestReport,
                            "baseline.txt",
                            ArtifactContent::Text {
                                body: format!("`{}` failed before any change:\n{}", failed.command, failed.output),
                            },
                        )
                        .await?;
                        journal.risks.push(format!(
                            "Baseline `{}` fails: {}",
                            failed.command,
                            truncate(&failed.summary, 300)
                        ));
                        return Err(escalate(
                            format!("baseline `{}` fails before any change", failed.command),
                            format!(
                                "a green `{}` on {}, or an explicit ask to fix it first",
                                failed.command, worktree.base
                            ),
                            "ran the project's verification on the untouched worktree",
                            "fix the baseline or re-queue with a ticket for it; nothing was changed",
                            EscalationTrigger::FailingBaseline,
                        ));
                    }
                    Err(e) => return ctx.finish_step(ticket, Err(e)).await,
                }
            }
        };
        let mut baseline = baseline;
        session.commands.label(&mut baseline);
        journal.done.push(format!(
            "Baseline green: {}",
            baseline
                .iter()
                .map(|c| format!("`{}` ({})", c.label(), c.verdict()))
                .collect::<Vec<_>>()
                .join(", ")
        ));

        // Prior work.
        let repo_key = worktree.repo.key().to_string();
        let query = RecallQuery::new(format!("{} {}", task.title, task.key()))
            .with_filter(MetadataFilter {
                repo: Some(repo_key.clone()),
                ..Default::default()
            })
            .with_k(self.config.memory_k);
        let memory: Vec<RecallHit> = match ctx.recall(&query).await {
            Ok(hits) => hits,
            Err(e) if degradable(&e) => {
                journal
                    .risks
                    .push(format!("Memory unavailable: {}", ctx.redact(&e.to_string())));
                Vec::new()
            }
            Err(e) => return Err(e),
        };
        // The team's own instruction files for coding agents; an agent that reads some itself
        // (Claude Code: CLAUDE.md) is not handed them twice.
        let agent = self.agent().map(str::to_string);
        let skip = match &agent {
            Some(name) => ctx.services().agent(name)?.reads_on_its_own(),
            None => Vec::new(),
        };
        let instructions = instructions::load(ctx, &worktree, &tree, &skip).await;
        if !instructions.is_empty() {
            journal.proof.push(format!(
                "followed the repository's instructions: {}",
                instructions
                    .iter()
                    .map(|f| f.path.as_str())
                    .collect::<Vec<_>>()
                    .join(", ")
            ));
        }
        let commands = session.commands.clone();
        let brief = Brief {
            mode: self.kind,
            task: &task,
            ask: &ask,
            memory: &memory,
            commands: &commands,
            instructions: &instructions,
        };
        let (plan, mut verification) = match &agent {
            Some(name) => self.delegate(ctx, &mut session, &brief, name, journal).await?,
            None => self.builtin(ctx, &mut session, &brief, &tree, journal).await?,
        };
        session.commands.label(&mut verification);
        journal.checks = verification.clone();
        let report = verification
            .iter()
            .map(|c| {
                format!(
                    "`{}` — {} in {} ms\n{}",
                    c.label(),
                    c.verdict(),
                    c.duration_ms,
                    c.output.trim()
                )
            })
            .collect::<Vec<_>>()
            .join("\n\n");
        ctx.emit_artifact(
            ArtifactKind::TestReport,
            "verification.txt",
            ArtifactContent::Text { body: report },
        )
        .await?;
        // The same, structured: what the timeline and dashboards read per stage.
        let stages: Vec<serde_json::Value> = verification
            .iter()
            .map(|c| {
                serde_json::json!({
                    "stage": if c.stage.is_empty() { "check" } else { c.stage.as_str() },
                    "command": c.command,
                    "passed": c.passed,
                    "duration_ms": c.duration_ms,
                    "tests": c.tests,
                })
            })
            .collect();
        ctx.emit_artifact(
            ArtifactKind::TestReport,
            "verification.json",
            ArtifactContent::Json {
                value: serde_json::json!({ "stages": stages }),
            },
        )
        .await?;
        if self.kind == ModeKind::Tester && !session.commands.coverage.is_empty() {
            // Informational: a coverage tool that fails is reported, it does not fail the run.
            let coverage = run_checks(ctx, &worktree, &session.commands.coverage).await?;
            for c in &coverage {
                journal.proof.push(format!(
                    "coverage `{}`: {}",
                    c.command,
                    if c.passed {
                        truncate(&c.summary, 200)
                    } else {
                        "FAILED (see coverage.txt)".into()
                    }
                ));
            }
            let body = coverage
                .iter()
                .map(|c| format!("`{}`\n{}", c.command, c.output.trim()))
                .collect::<Vec<_>>()
                .join("\n\n");
            ctx.emit_artifact(ArtifactKind::TestReport, "coverage.txt", ArtifactContent::Text { body })
                .await?;
        }

        // Package.
        let diff = ctx.diff(&worktree).await?;
        if diff.is_empty() {
            return Err(escalate(
                "the plan ran but changed nothing",
                "a ticket that needs a code change, or confirmation it is already done",
                "planned and executed every step",
                "check whether the ticket is already implemented",
                EscalationTrigger::Other,
            ));
        }
        if ctx.run().dry_run {
            return Ok(dry_run_outcome(
                ctx,
                &task,
                &worktree,
                &plan,
                &diff,
                &verification,
                std::mem::take(journal),
                ask,
            ));
        }
        let message = commit_message(self.kind, &plan, &task);
        let header = message.header();
        let commit: CommitId = match ctx.begin_step::<CommitId, _>("commit", &header).await? {
            StepStart::Replay(id) => id,
            StepStart::Run(ticket) => {
                let result = ctx
                    .commit(
                        &worktree,
                        CommitSpec {
                            message,
                            paths: Vec::new(),
                            author: None,
                        },
                    )
                    .await;
                ctx.finish_step(ticket, result).await?
            }
        };
        match ctx.begin_step::<(), _>("push", &commit).await? {
            StepStart::Replay(()) => {}
            StepStart::Run(ticket) => {
                let result = ctx.push(&worktree).await;
                ctx.finish_step(ticket, result).await?;
            }
        }
        let usage = ctx.usage();
        let footer = RunFooter {
            run_id: ctx.run().id,
            mode: self.kind,
            tokens: usage.prompt_tokens + usage.completion_tokens,
            cost: usage.cost,
        };
        let body = pr_body(&task, &plan, &diff, &verification, footer).to_string();
        // `None`: the repository has no PR host (plain `local_git`); the pushed branch is the delivery.
        let pr: Option<PullRequest> = match ctx
            .begin_step::<Option<PullRequest>, _>("pull_request", &commit)
            .await?
        {
            StepStart::Replay(pr) => pr,
            StepStart::Run(ticket) => {
                let request = PrRequest {
                    repo: worktree.repo.clone(),
                    head: worktree.branch.clone(),
                    base: worktree.base.clone(),
                    title: header.clone(),
                    body,
                    labels: vec!["ronin".into(), self.kind.to_string()],
                };
                let result = match ctx.open_draft_pr(request).await {
                    Ok(pr) => Ok(Some(pr)),
                    Err(RoninError::Unsupported(_)) => Ok(None),
                    Err(e) => Err(e),
                };
                ctx.finish_step(ticket, result).await?
            }
        };
        let delivered = pr.as_ref().map_or_else(
            || format!("branch `{}`", worktree.branch),
            |pr| format!("draft PR #{}", pr.number),
        );
        let link = pr
            .as_ref()
            .map_or_else(|| format!("{}@{commit}", worktree.branch), |pr| pr.url.clone());

        // Remember the PR, so the next run (and StatusReporter) can find it.
        let mut record = MemoryRecord::new(
            MemoryKind::PullRequest,
            format!(
                "{} for {} ({}): {}. Changed {}. Verified with {}.",
                upper_first(&delivered),
                task.key(),
                link,
                plan.restatement.trim(),
                diff.paths().collect::<Vec<_>>().join(", "),
                verification
                    .iter()
                    .map(|c| c.command.clone())
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
        );
        record.metadata.repo = Some(repo_key);
        record.metadata.task_key = Some(task.key().to_string());
        record.metadata.task_id = Some(task.id);
        record.metadata.run_id = Some(ctx.run().id);
        record.metadata.source = Some(link.clone());
        record.metadata.tags = vec!["ronin".into(), self.kind.to_string()];
        if let Err(e) = ctx.remember(vec![record]).await {
            if !degradable(&e) {
                return Err(e);
            }
            journal
                .risks
                .push(format!("PR not saved to memory: {}", ctx.redact(&e.to_string())));
        }

        // Report.
        journal.done.insert(
            0,
            format!(
                "{} {delivered} `{header}`: {} file(s), +{}/-{}",
                if pr.is_some() { "Opened" } else { "Pushed" },
                diff.files.len(),
                diff.insertions(),
                diff.deletions()
            ),
        );
        journal.done.push(format!(
            "Full verification passed: {}",
            verification
                .iter()
                .map(|c| format!("`{}` ({})", c.label(), c.verdict()))
                .collect::<Vec<_>>()
                .join(", ")
        ));
        let mut proof = vec![link.clone(), format!("commit {commit}")];
        proof.extend(
            verification
                .iter()
                .map(|c| format!("`{}` — {}", c.label(), c.verdict())),
        );
        for r in &plan.memory_refs {
            let hit = r
                .trim()
                .trim_start_matches(['M', 'm'])
                .parse::<usize>()
                .ok()
                .and_then(|n| memory.get(n.wrapping_sub(1)));
            if let Some(hit) = hit {
                proof.push(format!(
                    "{r}: {}",
                    hit.record
                        .metadata
                        .source
                        .clone()
                        .unwrap_or_else(|| hit.record.id.to_string())
                ));
            }
        }
        proof.append(&mut journal.proof);
        proof.push(format!("run {}", ctx.run().id));
        let mut risks: Vec<String> = plan.risks.clone();
        risks.extend(plan.unknowns.iter().map(|u| format!("Unknown: {u}")));
        if !plan.disagreement.trim().is_empty() {
            risks.push(format!("Disagreement: {}", plan.disagreement.trim()));
        }
        risks.append(&mut journal.risks);
        let card = StatusCard {
            ask: ask.clone(),
            done: std::mem::take(&mut journal.done),
            proof,
            risks,
            next: match &pr {
                Some(pr) => format!(
                    "Review draft PR #{}; promote it with --mark-ready when it holds up",
                    pr.number
                ),
                None => format!(
                    "Review branch `{}` and open a pull request from it; this repository has no PR host",
                    worktree.branch
                ),
            },
        };
        if let Some(target) = ctx.run().reply_to.clone() {
            draft_card(ctx, &target, format!("{}: {delivered}", task.key()), &card.to_string()).await?;
        }
        let lessons = format!(
            "{}: {} {} changed {} file(s) and passed {}. {}",
            task.key(),
            ensure_period(plan.restatement.trim()),
            upper_first(&delivered),
            diff.files.len(),
            verification
                .iter()
                .map(|c| format!("`{}`", c.command))
                .collect::<Vec<_>>()
                .join(", "),
            plan.risks.first().map_or_else(
                || "No open risks were noted.".to_string(),
                |r| format!("Watch: {}", ensure_period(r))
            )
        );
        Ok(ModeOutcome::success(card, ctx.redact(&lessons)))
    }

    /// Ronin's own engine: recon, plan, the BugFix reproduction, step-by-step edits and the full
    /// verification, each with its bounded fix loop.
    async fn builtin(
        &self,
        ctx: &mut RunContext,
        session: &mut Session<'_>,
        brief: &Brief<'_>,
        tree: &[String],
        journal: &mut Journal,
    ) -> Result<(Plan, Vec<CheckRun>)> {
        let task = brief.task;
        let full = session.commands.full();
        // Recon: the model picks what to read.
        let recon: Recon = ask_json(ctx, "recon", prompts::recon(brief, tree, self.config.max_read_files)).await?;
        let known: HashSet<&String> = tree.iter().collect();
        let picked: Vec<String> = recon
            .files
            .into_iter()
            .filter(|f| known.contains(f))
            .take(self.config.max_read_files)
            .collect();
        let files = session.views(ctx, picked).await?;
        let mut hits: Vec<SearchHit> = Vec::new();
        for term in recon.search.iter().filter(|t| t.trim().len() >= 3).take(4) {
            hits.extend(ctx.search_files(&session.worktree, term, 15).await?);
        }

        // Plan.
        let mut plan: Plan = ask_json(ctx, "plan", prompts::plan(brief, &files, &hits)).await?;
        if !plan.blocking_question.trim().is_empty() {
            journal
                .risks
                .extend(plan.unknowns.iter().map(|u| format!("Unknown: {u}")));
            return Err(escalate(
                format!("the ticket is ambiguous: {}", plan.blocking_question.trim()),
                "an answer on the ticket",
                "read the ticket, the related code and prior work",
                "answer the question on the ticket and re-queue",
                EscalationTrigger::AmbiguousRequirements,
            ));
        }
        if plan.steps.is_empty() {
            return Err(escalate(
                "no implementable steps came out of planning",
                "a more specific ticket",
                "planned against the ticket and the related code",
                "add detail or acceptance criteria and re-queue",
                EscalationTrigger::AmbiguousRequirements,
            ));
        }
        if plan.steps.len() > MAX_STEPS {
            return Err(escalate(
                format!("the plan needs {} steps (more than {MAX_STEPS})", plan.steps.len()),
                "a smaller ticket",
                "planned the change",
                "split the ticket and re-queue the parts",
                EscalationTrigger::Other,
            ));
        }
        for step in &mut plan.steps {
            step.files.retain(|f| RelPath::new(f).is_ok());
        }
        if self.kind == ModeKind::BugFix {
            split_reproduction(&mut plan);
        }
        let risk = ChangeRisk::assess(plan.files());
        if risk.requires_escalation() && !ctx.has_sensitive_override() {
            journal.risks.extend(risk.reasons());
            return Err(RoninError::escalation(Escalation::from_change_risk(&risk)));
        }
        ctx.emit_artifact(
            ArtifactKind::Plan,
            "plan.md",
            ArtifactContent::Text {
                body: plan.to_markdown(task.key()),
            },
        )
        .await?;
        journal.done.push(format!(
            "Planned {} step(s): {}",
            plan.steps.len(),
            plan.restatement.trim()
        ));

        // BugFix: a regression test that fails on the current code comes first. No reproduction,
        // no fix: a "fix" for a bug nobody could show is a guess.
        let mut first = 0;
        if self.kind == ModeKind::BugFix {
            let failing = reproduce(ctx, session, brief, &plan).await?;
            ctx.emit_artifact(
                ArtifactKind::TestReport,
                "reproduction.txt",
                ArtifactContent::Text {
                    body: format!(
                        "`{}` fails before the fix, as it should:\n{}",
                        failing.command, failing.output
                    ),
                },
            )
            .await?;
            journal.done.push(format!(
                "Reproduced: `{}` fails before the fix ({})",
                failing.command,
                truncate(&failing.summary, 200)
            ));
            first = 1;
        }

        // Execute, one step at a time, each checked.
        let step_check = session.commands.step_check();
        for index in first..plan.steps.len() {
            implement(ctx, session, brief, &plan, index, &step_check, String::new()).await?;
            journal
                .done
                .push(format!("Step {} done: {}", index + 1, plan.steps[index].title));
        }

        // Verify everything; a failure gets the same bounded fix loop as a step.
        let mut verification = run_checks(ctx, &session.worktree, &full).await?;
        if !all_passed(&verification) {
            let failing = feedback(&[], &verification);
            plan.steps.push(PlanStep {
                title: "Make the full verification pass".into(),
                files: session.changed.iter().cloned().collect(),
                verification: full.iter().map(ToString::to_string).collect::<Vec<_>>().join("; "),
            });
            let index = plan.steps.len() - 1;
            verification = implement(ctx, session, brief, &plan, index, &full, failing).await?;
        }
        Ok((plan, verification))
    }

    /// The coding-agent engine. The agent changes the worktree; Ronin checks what it left (the mode
    /// contract and sensitive areas on the real diff, then the full verification) and sends what
    /// it finds back, at most `max_fix_attempts` more times.
    async fn delegate(
        &self,
        ctx: &mut RunContext,
        session: &mut Session<'_>,
        brief: &Brief<'_>,
        agent: &str,
        journal: &mut Journal,
    ) -> Result<(Plan, Vec<CheckRun>)> {
        let full = session.commands.full();
        let mut reproduction = String::new();
        let mut steps = Vec::new();
        if self.kind == ModeKind::BugFix {
            let failing = reproduce_with_agent(ctx, session, brief, agent, journal).await?;
            ctx.emit_artifact(
                ArtifactKind::TestReport,
                "reproduction.txt",
                ArtifactContent::Text {
                    body: format!(
                        "`{}` fails before the fix, as it should:\n{}",
                        failing.command, failing.output
                    ),
                },
            )
            .await?;
            journal.done.push(format!(
                "Reproduced: `{}` fails before the fix ({})",
                failing.command,
                truncate(&failing.summary, 200)
            ));
            reproduction = format!("`{}` fails:\n{}", failing.command, failing.output);
            steps.push(PlanStep {
                title: "Add a regression test that reproduces the bug".into(),
                files: session.changed.iter().cloned().collect(),
                verification: format!("`{}` fails on the current code", failing.command),
            });
        }

        let attempts = 1 + self.config.max_fix_attempts;
        let mut notes = String::new();
        let mut last: Vec<CheckRun> = Vec::new();
        for attempt in 0..attempts {
            let prompt = prompts::agent_task(brief, AgentPhase::Implement, &reproduction, &notes);
            let outcome = agent_step(ctx, session, agent, &format!("implement-{attempt}"), prompt, journal).await?;
            let report: AgentReport = outcome
                .report
                .clone()
                .and_then(|r| serde_json::from_value(r).ok())
                .unwrap_or_default();
            let diff = ctx.diff(&session.worktree).await?;
            session.changed = diff.paths().map(str::to_string).collect();
            if self.kind == ModeKind::Tester && !report.bug.trim().is_empty() {
                return Err(bug_found(ctx, session, report.bug.trim()).await?);
            }
            let outside = ctx.review_changes(&diff).await?;
            let mut problems: Vec<String> = outside
                .iter()
                .map(|p| {
                    format!(
                        "`{p}` is outside what {} mode may change: restore it to its original content",
                        self.kind
                    )
                })
                .collect();
            if diff.is_empty() {
                problems.push("nothing changed in the worktree".into());
            }
            last = run_checks(ctx, &session.worktree, &full).await?;
            if problems.is_empty() && all_passed(&last) {
                if !outcome.ok {
                    journal.risks.push(format!(
                        "{agent} ended with `{}`, but its change passed every check",
                        outcome.end
                    ));
                }
                journal.done.push(format!(
                    "{agent} made the change in {} attempt(s); Ronin checked it",
                    attempt + 1
                ));
                let mut restatement = report.summary.trim().to_string();
                if restatement.is_empty() {
                    restatement = truncate(&outcome.result, 600);
                }
                steps.push(PlanStep {
                    title: format!("Change made by {agent}, checked by Ronin"),
                    files: session.changed.iter().cloned().collect(),
                    verification: full.iter().map(ToString::to_string).collect::<Vec<_>>().join("; "),
                });
                let plan = Plan {
                    restatement,
                    acceptance_criteria: brief.task.acceptance_criteria.clone(),
                    steps,
                    commit: report.commit,
                    risks: report.risks,
                    memory_refs: report.memory_refs,
                    disagreement: report.disagreement,
                    ..Plan::default()
                };
                return Ok((plan, last));
            }
            if !outcome.ok {
                problems.push(format!(
                    "you stopped before finishing (`{}`): {}",
                    outcome.end,
                    truncate(&outcome.result, 500)
                ));
            }
            notes = feedback(&problems, &last);
            tracing::info!(attempt = attempt + 1, %agent, "agent change not accepted yet; sending findings back");
        }
        ctx.emit_artifact(
            ArtifactKind::TestReport,
            "agent-failure.txt",
            ArtifactContent::Text { body: notes.clone() },
        )
        .await?;
        let failure = first_failure(&last).map_or_else(
            || "its change breaks the mode contract".to_string(),
            |f| format!("`{}` fails", f.command),
        );
        Err(escalate(
            format!("{agent} did not produce an acceptable change in {attempts} attempt(s): {failure}"),
            format!("a human look at the worktree on branch {}", session.worktree.branch),
            format!("{attempts} {agent} attempt(s), with Ronin's findings sent back each time"),
            "inspect the worktree, fix it by hand or narrow the ticket, then re-queue; nothing was committed",
            EscalationTrigger::Other,
        ))
    }

    /// The card for a run that stopped to ask: what was done, what blocked, what to do.
    async fn blocked(&self, ctx: &mut RunContext, escalation: Escalation, journal: Journal) -> Result<ModeOutcome> {
        let mut proof = journal.proof;
        proof.extend(
            journal
                .checks
                .iter()
                .map(|c| format!("`{}` — {}", c.command, if c.passed { "pass" } else { "FAIL" })),
        );
        proof.push(format!("run {}", ctx.run().id));
        let mut risks = journal.risks;
        risks.push(escalation.to_string());
        let card = StatusCard {
            ask: ask_of(ctx),
            done: journal.done,
            proof,
            risks,
            next: escalation.safest_next.clone(),
        };
        ctx.emit_artifact(
            ArtifactKind::RunLog,
            "blocked.md",
            ArtifactContent::Text {
                body: format!("{escalation}\n\n{card}"),
            },
        )
        .await?;
        if let Some(target) = ctx.run().reply_to.clone() {
            draft_card(
                ctx,
                &target,
                format!("{}: blocked", ctx.task().key()),
                &card.to_string(),
            )
            .await?;
        }
        Ok(ModeOutcome::blocked(escalation, card))
    }
}

fn ensure_period(s: &str) -> String {
    let s = s.trim();
    if s.ends_with(['.', '!', '?']) {
        s.to_string()
    } else {
        format!("{s}.")
    }
}

fn ask_of(ctx: &RunContext) -> String {
    let verb = match ctx.mode() {
        ModeKind::BugFix => "Fix",
        ModeKind::Tester => "Add tests for",
        ModeKind::Docs => "Document",
        _ => "Implement",
    };
    ctx.run()
        .ask
        .clone()
        .unwrap_or_else(|| format!("{verb} {}: {}", ctx.task().key(), ctx.task().title))
}

#[async_trait]
impl AgentMode for DevelopmentMode {
    fn kind(&self) -> ModeKind {
        self.kind
    }

    /// Cheap checks before any tokens or tool time: a reply channel in contract, a repository,
    /// and a ticket with enough substance to implement.
    async fn preflight(&self, ctx: &RunContext) -> Result<()> {
        check_reply_target(self.kind(), ctx.run())?;
        ctx.repo()?;
        if let Some(agent) = self.agent() {
            ctx.services().agent(agent)?;
        }
        let task = ctx.task();
        if task.acceptance_criteria.is_empty() && task.description.trim().chars().count() < 40 {
            return Err(escalate(
                format!("{} has no acceptance criteria and almost no description", task.key()),
                "acceptance criteria on the ticket",
                "read the ticket title and description",
                "add acceptance criteria and re-queue",
                EscalationTrigger::AmbiguousRequirements,
            ));
        }
        Ok(())
    }

    async fn execute(&self, ctx: &mut RunContext) -> Result<ModeOutcome> {
        let mut journal = Journal::default();
        match self.develop(ctx, &mut journal).await {
            Err(RoninError::Escalation(escalation)) => self.blocked(ctx, *escalation, journal).await,
            other => other,
        }
    }
}

/// A dry run stops after verification: the change sits uncommitted in the worktree for review.
#[allow(clippy::too_many_arguments)]
fn dry_run_outcome(
    ctx: &RunContext,
    task: &Task,
    worktree: &Worktree,
    plan: &Plan,
    diff: &DiffStat,
    verification: &[CheckRun],
    mut journal: Journal,
    ask: String,
) -> ModeOutcome {
    journal.done.insert(
        0,
        format!(
            "Dry run: made and verified the change, nothing committed, pushed or opened: {} file(s), +{}/-{}",
            diff.files.len(),
            diff.insertions(),
            diff.deletions()
        ),
    );
    let mut proof: Vec<String> = diff.paths().map(|p| format!("changed `{p}`")).collect();
    proof.extend(
        verification
            .iter()
            .map(|c| format!("`{}` — {}", c.command, if c.passed { "pass" } else { "FAIL" })),
    );
    proof.append(&mut journal.proof);
    proof.push(format!("worktree {}", worktree.path.display()));
    proof.push(format!("run {}", ctx.run().id));
    let mut risks = plan.risks.clone();
    risks.append(&mut journal.risks);
    let card = StatusCard {
        ask,
        done: journal.done,
        proof,
        risks,
        next: format!(
            "Inspect the change in the worktree; run `ronin run {} --mode {}` without --dry-run to commit it and open a draft PR",
            task.key(),
            ctx.mode()
        ),
    };
    ModeOutcome::success(card, String::new())
}

fn upper_first(text: &str) -> String {
    let mut chars = text.chars();
    chars
        .next()
        .map_or_else(String::new, |c| c.to_uppercase().chain(chars).collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    use prompts::CommitPlan;
    use ronin_core::mock::sample_task;

    #[test]
    fn commit_messages_always_validate() {
        let task = sample_task("PROJ-42", "Add login rate limit");
        let mut plan = Plan {
            commit: CommitPlan {
                kind: "feat".into(),
                scope: "auth".into(),
                subject: "rate limit logins per IP.".into(),
            },
            restatement: "Limit failed logins per IP.".into(),
            ..Default::default()
        };
        assert_eq!(
            commit_message(ModeKind::Development, &plan, &task).header(),
            "feat(auth): rate limit logins per IP"
        );

        plan.commit = CommitPlan {
            kind: "nonsense".into(),
            scope: "has space".into(),
            subject: "x".repeat(120),
        };
        let m = commit_message(ModeKind::Development, &plan, &task);
        assert!(m.validate().is_ok(), "{}", m.header());
        assert!(m.header().starts_with("feat: xxx"));

        let mut bug = task.clone();
        bug.kind = TaskKind::Bug;
        plan.commit = CommitPlan::default();
        assert_eq!(
            commit_message(ModeKind::Development, &plan, &bug).header(),
            "fix: add login rate limit"
        );
    }

    #[test]
    fn feedback_carries_errors_and_the_failing_output() {
        let checks = vec![CheckRun {
            command: "cargo check".into(),
            passed: false,
            summary: "error".into(),
            output: "error[E0425]: cannot find value `x`".into(),
            duration_ms: 1,
            stage: String::new(),
            tests: None,
        }];
        let text = feedback(&["the `find` text for `src/lib.rs` is not in the file".into()], &checks);
        assert!(text.starts_with("- the `find` text"));
        assert!(text.contains("`cargo check` failed:\nerror[E0425]"));
    }
}
