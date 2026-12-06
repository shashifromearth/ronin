//! Review: draft review comments with severity tags. Never approves, requests changes or pushes:
//! the contract has no commit capability and the comment is a draft a human releases.
//!
//! 1. What to review: a PR named in the ask (`#17`, a PR URL), else one the ticket links to, else
//!    the newest open PR that mentions the ticket; or a branch (`review branch feature/x`), diffed
//!    against the default branch. Nothing found stops with a question, before any tokens.
//! 2. The diff, redacted, parsed into files and the new-side lines each hunk touches.
//! 3. One model call for the review, as JSON.
//! 4. Validation in plain code: a comment on a file outside the diff is dropped, a line outside
//!    the diff's hunks becomes a file-level comment, severities are normalised and sorted.
//! 5. The review as an artifact, a `PrComment` draft on the PR (held for a human under the
//!    default policy), the card, and memory of the findings.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::LazyLock;

use async_trait::async_trait;
use regex::Regex;
use ronin_core::artifact::{ArtifactContent, ArtifactKind};
use ronin_core::context::RunContext;
use ronin_core::draft::{ChannelKind, DraftTarget};
use ronin_core::memory::{MemoryKind, MemoryRecord};
use ronin_core::mode::ModeKind;
use ronin_core::repo::RepoRef;
use ronin_core::report::{Escalation, EscalationTrigger, StatusCard};
use ronin_core::task::TaskLinkKind;
use ronin_core::traits::llm::{ChatMessage, ChatRequest, ResponseFormat};
use ronin_core::traits::mode::{AgentMode, ModeOutcome};
use ronin_core::traits::scm::{PrState, PullRequest};
use ronin_core::{Result, RoninError};
use serde::{Deserialize, Serialize};
use serde_json::json;

use crate::util::{ask_json, blocked_outcome, check_reply_target, degradable, draft_card, redact_card, truncate};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ReviewConfig {
    /// Diff text shown to the model; the rest is listed by file name only.
    pub max_diff_chars: usize,
    pub max_comments: usize,
}

impl Default for ReviewConfig {
    fn default() -> Self {
        Self {
            max_diff_chars: 80_000,
            max_comments: 25,
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct ReviewMode {
    config: ReviewConfig,
}

impl ReviewMode {
    pub fn new() -> Self {
        Self::default()
    }

    #[must_use]
    pub fn with_config(mut self, config: ReviewConfig) -> Self {
        self.config = config;
        self
    }
}

const SYSTEM: &str = "You are Ronin, a senior software engineer, in Review mode: draft review comments with \
severity tags. You never approve, request changes or push. Review what the diff changes, not the code around it. \
Prioritise correctness, security, data loss, concurrency and missing tests over style. Every comment names a file \
from the diff and, when it is about specific code, a line number on the new side of the diff. Be specific and \
kind; suggest the fix. Do not invent problems to look thorough: an empty list is a valid review. Reply with JSON \
only, matching the requested shape.";

/// Severity tags, most severe first.
pub const SEVERITIES: &[&str] = &["blocker", "major", "minor", "nit", "question"];

/// What is being reviewed.
#[derive(Debug, Clone, PartialEq)]
pub enum Target {
    PullRequest(PullRequest),
    Branch { repo: RepoRef, base: String, head: String },
}

impl Target {
    fn label(&self) -> String {
        match self {
            Self::PullRequest(pr) => format!("PR #{}", pr.number),
            Self::Branch { head, base, .. } => format!("branch `{head}` against `{base}`"),
        }
    }
}

/// One changed file: its path and the new-side lines the diff's hunks cover.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DiffFile {
    pub path: String,
    pub lines: BTreeSet<u32>,
    pub insertions: usize,
    pub deletions: usize,
}

static HUNK: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^@@ -\d+(?:,\d+)? \+(\d+)(?:,(\d+))? @@").expect("valid regex"));
static ASK_PR: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)(?:/pulls?/|/pull-requests/|/merge_requests/|\bPR\s*#?|#)(\d+)\b").expect("valid regex")
});
static ASK_BRANCH: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)\bbranch[:\s]+`?([A-Za-z0-9._/-]+)`?").expect("valid regex"));

/// Files and new-side line numbers from a unified diff.
pub fn parse_diff(diff: &str) -> Vec<DiffFile> {
    let mut files: Vec<DiffFile> = Vec::new();
    let mut line = 0u32;
    for raw in diff.lines() {
        if let Some(rest) = raw.strip_prefix("diff --git ") {
            let path = rest.rsplit_once(" b/").map_or(rest, |(_, b)| b).to_string();
            files.push(DiffFile {
                path,
                ..Default::default()
            });
            continue;
        }
        let Some(file) = files.last_mut() else { continue };
        if raw.starts_with("+++ ") || raw.starts_with("--- ") {
            continue;
        }
        if let Some(caps) = HUNK.captures(raw) {
            line = caps[1].parse().unwrap_or(0);
            continue;
        }
        match raw.chars().next() {
            Some('+') => {
                file.lines.insert(line);
                file.insertions += 1;
                line += 1;
            }
            Some('-') => file.deletions += 1,
            Some(' ') => {
                file.lines.insert(line);
                line += 1;
            }
            _ => {}
        }
    }
    files
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Comment {
    pub severity: String,
    pub path: String,
    /// New-side line; 0 for a file-level comment.
    pub line: u32,
    pub body: String,
    pub suggestion: String,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Review {
    pub summary: String,
    pub comments: Vec<Comment>,
    pub tests_assessment: String,
    #[serde(skip_deserializing)]
    pub dropped: usize,
    #[serde(skip_deserializing)]
    pub relocated: usize,
}

fn normalize_severity(s: &str) -> String {
    let s = s.trim().to_ascii_lowercase();
    match s.as_str() {
        "blocker" | "critical" | "blocking" => "blocker",
        "major" | "high" | "important" => "major",
        "minor" | "medium" | "low" => "minor",
        "question" | "q" => "question",
        _ => "nit",
    }
    .to_string()
}

/// Comments must be about the diff: unknown files are dropped, unknown lines become file-level.
pub fn validate(mut review: Review, files: &[DiffFile], max: usize) -> Review {
    let by_path: BTreeMap<&str, &DiffFile> = files.iter().map(|f| (f.path.as_str(), f)).collect();
    let before = review.comments.len();
    review
        .comments
        .retain(|c| !c.body.trim().is_empty() && by_path.contains_key(c.path.as_str()));
    review.dropped = before - review.comments.len();
    for c in &mut review.comments {
        c.severity = normalize_severity(&c.severity);
        if c.line != 0 && !by_path[c.path.as_str()].lines.contains(&c.line) {
            c.line = 0;
            review.relocated += 1;
        }
    }
    review.comments.sort_by_key(|c| {
        SEVERITIES
            .iter()
            .position(|s| *s == c.severity)
            .unwrap_or(SEVERITIES.len())
    });
    review.comments.truncate(max);
    review
}

pub fn to_markdown(target: &str, review: &Review) -> String {
    let mut out = format!("Ronin review of {target} (draft comments; Ronin never approves or requests changes)\n\n");
    out.push_str(review.summary.trim());
    out.push('\n');
    if !review.tests_assessment.trim().is_empty() {
        out.push_str(&format!("\nTests: {}\n", review.tests_assessment.trim()));
    }
    if review.comments.is_empty() {
        out.push_str("\nNo comments: nothing in the diff needs a change.\n");
    } else {
        out.push('\n');
    }
    for c in &review.comments {
        let place = if c.line == 0 {
            format!("`{}`", c.path)
        } else {
            format!("`{}:{}`", c.path, c.line)
        };
        out.push_str(&format!("- **[{}]** {place}: {}\n", c.severity, c.body.trim()));
        if !c.suggestion.trim().is_empty() {
            out.push_str(&format!("  Suggestion: {}\n", c.suggestion.trim()));
        }
    }
    out
}

fn ask_of(ctx: &RunContext) -> String {
    ctx.run()
        .ask
        .clone()
        .unwrap_or_else(|| format!("Review the change for {}: {}", ctx.task().key(), ctx.task().title))
}

fn no_target(key: &str, tried: &str) -> RoninError {
    RoninError::escalation(
        Escalation::new(
            format!("nothing to review for {key}"),
            "a PR number or a branch: `--ask \"review #17\"` or `--ask \"review branch feature/x\"`",
            tried,
            "re-queue with the PR or branch to review",
        )
        .with_trigger(EscalationTrigger::AmbiguousRequirements),
    )
}

impl ReviewMode {
    async fn target(&self, ctx: &RunContext, ask: &str) -> Result<Target> {
        let repo = ctx.repo()?.clone();
        let key = ctx.task().key().to_string();
        if let Some(caps) = ASK_BRANCH.captures(ask) {
            return Ok(Target::Branch {
                base: repo.default_branch.clone(),
                head: caps[1].to_string(),
                repo,
            });
        }
        let mut numbers: Vec<u64> = ASK_PR.captures_iter(ask).filter_map(|c| c[1].parse().ok()).collect();
        if numbers.is_empty() {
            let slug = repo.slug().to_lowercase();
            numbers = ctx
                .task()
                .links
                .iter()
                .filter(|l| l.kind == TaskLinkKind::PullRequest && l.url.to_lowercase().contains(&slug))
                .filter_map(|l| ASK_PR.captures(&l.url)?.get(1)?.as_str().parse().ok())
                .collect();
        }
        if let Some(number) = numbers.first() {
            return ctx.get_pull_request(&repo, *number).await.map(Target::PullRequest);
        }
        let found = match ctx.find_pull_requests(&repo, &key).await {
            Ok(found) => found,
            Err(e) if degradable(&e) => {
                return Err(no_target(
                    &key,
                    &format!("searched pull requests: {}", ctx.redact(&e.to_string())),
                ));
            }
            Err(e) => return Err(e),
        };
        found
            .into_iter()
            .filter(|p| matches!(p.state, PrState::Open | PrState::Draft))
            .max_by_key(|p| p.updated_at)
            .map(Target::PullRequest)
            .ok_or_else(|| {
                no_target(
                    &key,
                    "looked for a PR in the ask, in the ticket's links, and open PRs that mention the ticket",
                )
            })
    }

    async fn diff(&self, ctx: &RunContext, target: &Target) -> Result<String> {
        let result = match target {
            Target::PullRequest(pr) => ctx.pull_request_diff(&pr.repo, pr.number).await,
            Target::Branch { repo, base, head } => ctx.compare(repo, base, head).await,
        };
        result.map_err(|e| {
            let why = match &e {
                RoninError::Unsupported(why) => why.clone(),
                RoninError::NotFound { entity, id } => format!("{entity} `{id}` not found"),
                _ => return e,
            };
            RoninError::escalation(
                Escalation::new(
                    format!("cannot read the diff of {}: {why}", target.label()),
                    "a PR on a host Ronin can read, or a branch that exists",
                    "asked the SCM provider for the diff",
                    "re-queue with a reviewable PR or branch",
                )
                .with_trigger(EscalationTrigger::MissingAccess),
            )
        })
    }

    fn request(&self, ctx: &RunContext, ask: &str, target: &Target, diff: &str, files: &[DiffFile]) -> ChatRequest {
        let t = ctx.task();
        let mut user = format!("Ticket {}: {}\nRequest: {ask}\n", t.key(), t.title);
        if !t.acceptance_criteria.is_empty() {
            user.push_str("Acceptance criteria:\n");
            for ac in &t.acceptance_criteria {
                user.push_str(&format!("- {ac}\n"));
            }
        }
        if let Target::PullRequest(pr) = target {
            user.push_str(&format!(
                "\nPull request #{}: {}\n{}\nChecks: {}. Review state: {}.\n",
                pr.number,
                pr.title,
                truncate(&pr.body, 3_000),
                pr.checks,
                pr.review
            ));
        }
        user.push_str("\nChanged files: ");
        user.push_str(
            &files
                .iter()
                .map(|f| format!("{} (+{}/-{})", f.path, f.insertions, f.deletions))
                .collect::<Vec<_>>()
                .join(", "),
        );
        let shown = truncate(diff, self.config.max_diff_chars);
        user.push_str(&format!("\n\nDiff:\n{shown}\n"));
        if shown.len() < diff.len() {
            user.push_str("(The diff was cut; review what is shown and say the rest was not reviewed.)\n");
        }
        user.push_str(&format!(
            "\nPhase: review. `summary`: two or three sentences on what the change does and whether it meets the \
             ticket. `comments`: at most {}, each with severity ({}), the file `path`, the new-side `line` (0 for a \
             file-level comment), the `body`, and a concrete `suggestion` (may be empty). `tests_assessment`: are the \
             changes tested?",
            self.config.max_comments,
            SEVERITIES.join("/")
        ));
        let schema = json!({
            "type": "object", "additionalProperties": false, "required": ["summary", "comments", "tests_assessment"],
            "properties": {
                "summary": { "type": "string" },
                "tests_assessment": { "type": "string" },
                "comments": { "type": "array", "items": {
                    "type": "object", "additionalProperties": false,
                    "required": ["severity", "path", "line", "body", "suggestion"],
                    "properties": {
                        "severity": { "type": "string" }, "path": { "type": "string" }, "line": { "type": "integer" },
                        "body": { "type": "string" }, "suggestion": { "type": "string" }
                    }
                }}
            }
        });
        ChatRequest::new(vec![ChatMessage::system(SYSTEM), ChatMessage::user(user)])
            .with_temperature(0.1)
            .with_max_tokens(4_000)
            .with_response_format(ResponseFormat::JsonSchema {
                name: "review".into(),
                schema,
            })
    }

    async fn review(&self, ctx: &mut RunContext, ask: &str) -> Result<ModeOutcome> {
        let target = self.target(ctx, ask).await?;
        let label = target.label();
        let diff = self.diff(ctx, &target).await?;
        let files = parse_diff(&diff);
        if files.is_empty() {
            return Err(RoninError::escalation(
                Escalation::new(
                    format!("{label} has no changes to review"),
                    "a PR or branch with changes",
                    "read its diff",
                    "check the PR or branch name and re-queue",
                )
                .with_trigger(EscalationTrigger::AmbiguousRequirements),
            ));
        }
        let request = self.request(ctx, ask, &target, &diff, &files);
        let review: Review = ask_json(ctx, "review", request).await?;
        let review = validate(review, &files, self.config.max_comments);
        let body = ctx.redact(&to_markdown(&label, &review));
        ctx.emit_artifact(
            ArtifactKind::ReviewComments,
            "review.md",
            ArtifactContent::Text { body: body.clone() },
        )
        .await?;
        ctx.emit_artifact(
            ArtifactKind::Other,
            "review.json",
            ArtifactContent::Json {
                value: json!({ "target": label, "review": review, "files": files.iter().map(|f| &f.path).collect::<Vec<_>>() }),
            },
        )
        .await?;

        // The review goes on the PR, as a draft a human releases.
        let mut drafted = None;
        if let Target::PullRequest(pr) = &target
            && pr.repo.provider != ronin_core::repo::ScmKind::LocalGit
        {
            let address = format!("{}/{}#{}", pr.repo.owner, pr.repo.name, pr.number);
            let target = DraftTarget::new(ChannelKind::PrComment, address);
            let id = draft_card(ctx, &target, format!("Review of PR #{}", pr.number), &body).await?;
            drafted = Some(id);
        }

        let count = |s: &str| review.comments.iter().filter(|c| c.severity == s).count();
        let insertions: usize = files.iter().map(|f| f.insertions).sum();
        let deletions: usize = files.iter().map(|f| f.deletions).sum();
        let mut done = vec![format!(
            "Reviewed {label}: {} file(s), +{insertions}/-{deletions}",
            files.len()
        )];
        done.push(format!(
            "{} comment(s): {} blocker, {} major, {} minor, {} nit, {} question",
            review.comments.len(),
            count("blocker"),
            count("major"),
            count("minor"),
            count("nit"),
            count("question")
        ));
        let mut proof = Vec::new();
        if let Target::PullRequest(pr) = &target {
            proof.push(pr.url.clone());
            proof.push(format!("checks {} · review {}", pr.checks, pr.review));
        }
        if let Some(id) = drafted {
            proof.push(format!("draft {id} (PR comment, held for approval)"));
        }
        proof.push(format!("run {}", ctx.run().id));
        let mut risks: Vec<String> = review
            .comments
            .iter()
            .filter(|c| c.severity == "blocker" || c.severity == "major")
            .map(|c| format!("[{}] {}: {}", c.severity, c.path, truncate(&c.body, 160)))
            .collect();
        if review.dropped > 0 {
            risks.push(format!(
                "{} comment(s) about files outside the diff were dropped",
                review.dropped
            ));
        }
        if diff.len() > self.config.max_diff_chars {
            risks.push("The diff was larger than the review window; only its first part was reviewed".into());
        }
        let next = match drafted {
            Some(id) => format!(
                "Read the drafted review and release it to post it on the PR: `ronin drafts approve {id} --send`"
            ),
            None => "Read review.md; this target has no PR to comment on".to_string(),
        };
        let card = redact_card(
            ctx,
            StatusCard {
                ask: ask.to_string(),
                done,
                proof,
                risks,
                next,
            },
        );
        if let Some(target) = ctx.run().reply_to.clone() {
            draft_card(ctx, &target, format!("Review: {label}"), &card.to_string()).await?;
        }

        let key = ctx.task().key().to_string();
        let mut record = MemoryRecord::new(
            MemoryKind::PullRequest,
            ctx.redact(&format!(
                "Review of {label} for {key}: {} {} blocker(s), {} major.",
                review.summary.trim(),
                count("blocker"),
                count("major")
            )),
        );
        let repo = match &target {
            Target::PullRequest(pr) => &pr.repo,
            Target::Branch { repo, .. } => repo,
        };
        record.metadata.repo = Some(repo.key().to_string());
        record.metadata.task_key = Some(key.clone());
        record.metadata.task_id = Some(ctx.task().id);
        record.metadata.run_id = Some(ctx.run().id);
        record.metadata.tags = vec!["ronin".into(), "review".into()];
        if let Err(e) = ctx.remember(vec![record]).await
            && !degradable(&e)
        {
            return Err(e);
        }
        let lessons = ctx.redact(&format!(
            "{key}: reviewed {label}. {} {} blocker(s) and {} major comment(s) drafted.",
            review.summary.trim(),
            count("blocker"),
            count("major")
        ));
        Ok(ModeOutcome::success(card, lessons))
    }
}

#[async_trait]
impl AgentMode for ReviewMode {
    fn kind(&self) -> ModeKind {
        ModeKind::Review
    }

    async fn preflight(&self, ctx: &RunContext) -> Result<()> {
        check_reply_target(self.kind(), ctx.run())?;
        ctx.repo().map(|_| ())
    }

    async fn execute(&self, ctx: &mut RunContext) -> Result<ModeOutcome> {
        let ask = ask_of(ctx);
        match self.review(ctx, &ask).await {
            Err(RoninError::Escalation(escalation)) => {
                blocked_outcome(ctx, *escalation, ask, Vec::new(), Vec::new()).await
            }
            other => other,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const DIFF: &str = "diff --git a/src/lib.rs b/src/lib.rs\n--- a/src/lib.rs\n+++ b/src/lib.rs\n@@ -1,3 +1,4 @@\n pub fn limit() -> u32 {\n-    10\n+    5\n+    // five\n }\ndiff --git a/README.md b/README.md\n--- /dev/null\n+++ b/README.md\n@@ -0,0 +1 @@\n+hi\n";

    #[test]
    fn parses_new_side_lines() {
        let files = parse_diff(DIFF);
        assert_eq!(files.len(), 2);
        assert_eq!(files[0].path, "src/lib.rs");
        assert_eq!(files[0].lines.iter().copied().collect::<Vec<_>>(), vec![1, 2, 3, 4]);
        assert_eq!((files[0].insertions, files[0].deletions), (2, 1));
        assert_eq!(files[1].lines.iter().copied().collect::<Vec<_>>(), vec![1]);
    }

    #[test]
    fn comments_must_be_about_the_diff() {
        let files = parse_diff(DIFF);
        let review = Review {
            comments: vec![
                Comment {
                    severity: "nit".into(),
                    path: "src/lib.rs".into(),
                    line: 3,
                    body: "comment says what".into(),
                    ..Default::default()
                },
                Comment {
                    severity: "Critical".into(),
                    path: "src/lib.rs".into(),
                    line: 99,
                    body: "limit too low".into(),
                    ..Default::default()
                },
                Comment {
                    severity: "major".into(),
                    path: "src/elsewhere.rs".into(),
                    line: 1,
                    body: "not in the diff".into(),
                    ..Default::default()
                },
            ],
            ..Default::default()
        };
        let review = validate(review, &files, 10);
        assert_eq!(review.dropped, 1);
        assert_eq!(review.relocated, 1);
        assert_eq!(review.comments[0].severity, "blocker");
        assert_eq!(review.comments[0].line, 0, "line 99 is not in the diff");
        assert_eq!(review.comments[1].line, 3);
        let md = to_markdown("PR #17", &review);
        assert!(md.contains("- **[blocker]** `src/lib.rs`: limit too low"));
        assert!(md.contains("- **[nit]** `src/lib.rs:3`: comment says what"));
    }

    #[test]
    fn finds_targets_in_the_ask() {
        let prs = |s: &str| -> Vec<String> { ASK_PR.captures_iter(s).map(|c| c[1].to_string()).collect() };
        assert_eq!(prs("review #17 please"), vec!["17"]);
        assert_eq!(prs("look at PR 23"), vec!["23"]);
        assert_eq!(prs("https://github.com/acme/api/pull/5"), vec!["5"]);
        assert!(prs("review the login change").is_empty());
        let branch = ASK_BRANCH.captures("review branch `feature/rate-limit`").unwrap();
        assert_eq!(&branch[1], "feature/rate-limit");
    }
}
