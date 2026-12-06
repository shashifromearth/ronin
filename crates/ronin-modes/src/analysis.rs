//! Analysis: a report on risks, hotspots and dependency impact for the ticket's area. Never
//! changes code (the contract has no write capability, so `RunContext` refuses any write).
//!
//! 1. Evidence, read-only: the repository tree, its dependency manifests, git churn over the
//!    last 90 days (the real hotspots), the files the model picks to read, search hits, and
//!    memory of prior work.
//! 2. One model call for the report, as JSON, grounded in that evidence.
//! 3. Validation in plain code: a file the model names that is not in the repository is dropped
//!    (and counted), severities are normalised, risks are sorted most severe first.
//! 4. The report as an artifact, the card, a memory of the findings, and a draft to the reply
//!    target. Without a model the report is built from the evidence alone and says so.

use std::collections::HashSet;

use async_trait::async_trait;
use ronin_core::artifact::{ArtifactContent, ArtifactKind};
use ronin_core::context::RunContext;
use ronin_core::memory::{MemoryKind, MemoryRecord, MetadataFilter, RecallHit, RecallQuery};
use ronin_core::mode::ModeKind;
use ronin_core::report::StatusCard;
use ronin_core::traits::llm::{ChatMessage, ChatRequest, ResponseFormat};
use ronin_core::traits::mode::{AgentMode, ModeOutcome};
use ronin_core::traits::scm::{FileChurn, Worktree};
use ronin_core::traits::workspace::SearchHit;
use ronin_core::{Result, RoninError};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::util::{ask_json, blocked_outcome, check_reply_target, degradable, draft_card, truncate};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct AnalysisConfig {
    pub tree_limit: usize,
    pub max_read_files: usize,
    pub max_file_chars: usize,
    pub max_prompt_file_chars: usize,
    /// History window for churn hotspots.
    pub churn_days: u32,
    pub memory_k: usize,
}

impl Default for AnalysisConfig {
    fn default() -> Self {
        Self {
            tree_limit: 800,
            max_read_files: 10,
            max_file_chars: 12_000,
            max_prompt_file_chars: 50_000,
            churn_days: 90,
            memory_k: 6,
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct AnalysisMode {
    config: AnalysisConfig,
}

impl AnalysisMode {
    pub fn new() -> Self {
        Self::default()
    }

    #[must_use]
    pub fn with_config(mut self, config: AnalysisConfig) -> Self {
        self.config = config;
        self
    }
}

/// Files that declare dependencies, by file name.
const MANIFESTS: &[&str] = &[
    "Cargo.toml",
    "package.json",
    "go.mod",
    "pyproject.toml",
    "requirements.txt",
    "Pipfile",
    "pom.xml",
    "build.gradle",
    "build.gradle.kts",
    "Gemfile",
    "composer.json",
    "Directory.Packages.props",
];

const SYSTEM: &str = "You are Ronin, a senior software engineer, in Analysis mode: produce a report on risks, \
hotspots and dependency impact. You never change code. Ground every claim in the evidence shown: name real files, \
and say what you could not check instead of guessing. Reply with JSON only, matching the requested shape.";

/// What the model is asked to read first.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
struct Recon {
    files: Vec<String>,
    search: Vec<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Risk {
    pub severity: String,
    pub title: String,
    pub detail: String,
    pub files: Vec<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Hotspot {
    pub path: String,
    pub why: String,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Report {
    pub summary: String,
    pub risks: Vec<Risk>,
    pub hotspots: Vec<Hotspot>,
    pub dependency_impact: Vec<String>,
    pub recommendations: Vec<String>,
    pub open_questions: Vec<String>,
    /// Filled in by validation, not the model.
    #[serde(skip_deserializing)]
    pub dropped_references: usize,
    #[serde(skip_deserializing)]
    pub from_evidence_only: bool,
}

/// Everything the report is built from.
struct Evidence {
    worktree: Worktree,
    tree: Vec<String>,
    manifests: Vec<(String, String)>,
    churn: Vec<FileChurn>,
    files: Vec<(String, String)>,
    hits: Vec<SearchHit>,
    memory: Vec<RecallHit>,
    gaps: Vec<String>,
}

fn ask_of(ctx: &RunContext) -> String {
    ctx.run().ask.clone().unwrap_or_else(|| {
        format!(
            "Analyse the risks, hotspots and dependency impact of {}: {}",
            ctx.task().key(),
            ctx.task().title
        )
    })
}

fn severity_rank(s: &str) -> u8 {
    match s {
        "critical" => 0,
        "high" => 1,
        "medium" => 2,
        _ => 3,
    }
}

fn normalize_severity(s: &str) -> String {
    let s = s.trim().to_ascii_lowercase();
    match s.as_str() {
        "critical" | "blocker" => "critical",
        "high" | "major" => "high",
        "medium" | "moderate" => "medium",
        _ => "low",
    }
    .to_string()
}

fn brief(ctx: &RunContext, ask: &str) -> String {
    let t = ctx.task();
    let mut out = format!("Ticket {} ({}): {}\nRequest: {ask}\n", t.key(), t.kind, t.title);
    if !t.description.trim().is_empty() {
        out.push_str(&format!("\nDescription:\n{}\n", truncate(&t.description, 3_000)));
    }
    if !t.acceptance_criteria.is_empty() {
        out.push_str("\nAcceptance criteria:\n");
        for ac in &t.acceptance_criteria {
            out.push_str(&format!("- {ac}\n"));
        }
    }
    out
}

fn request(user: String, name: &str, schema: Value, max_tokens: u32) -> ChatRequest {
    ChatRequest::new(vec![ChatMessage::system(SYSTEM), ChatMessage::user(user)])
        .with_temperature(0.1)
        .with_max_tokens(max_tokens)
        .with_response_format(ResponseFormat::JsonSchema {
            name: name.into(),
            schema,
        })
}

impl AnalysisMode {
    async fn read(&self, ctx: &mut RunContext, worktree: &Worktree, path: &str, budget: &mut usize) -> Option<String> {
        match ctx.read_file(worktree, path).await {
            Ok(Some(content)) => {
                let content = truncate(&content, self.config.max_file_chars);
                let size = content.chars().count();
                if size > *budget {
                    return None;
                }
                *budget -= size;
                Some(content)
            }
            _ => None,
        }
    }

    async fn gather(&self, ctx: &mut RunContext, ask: &str) -> Result<Evidence> {
        let worktree = ctx.prepare_worktree().await?;
        let tree = ctx.list_files(&worktree, self.config.tree_limit).await?;
        let mut gaps = Vec::new();
        let mut budget = self.config.max_prompt_file_chars;

        // Root manifests first, then nested ones, at most four.
        let mut manifest_paths: Vec<&String> = tree
            .iter()
            .filter(|p| MANIFESTS.iter().any(|m| p.rsplit('/').next() == Some(*m)))
            .collect();
        manifest_paths.sort_by_key(|p| (p.matches('/').count(), (*p).clone()));
        let mut manifests = Vec::new();
        for path in manifest_paths.into_iter().take(4) {
            if let Some(content) = self.read(ctx, &worktree, path, &mut budget).await {
                manifests.push((path.clone(), content));
            }
        }

        let churn = match ctx.file_churn(&worktree, self.config.churn_days, 15).await {
            Ok(churn) => churn,
            Err(e) if degradable(&e) => {
                gaps.push(format!("git history: {}", ctx.redact(&e.to_string())));
                Vec::new()
            }
            Err(e) => return Err(e),
        };

        let repo_key = worktree.repo.key().to_string();
        let query = RecallQuery::new(format!("{} {}", ctx.task().title, ctx.task().key()))
            .with_filter(MetadataFilter {
                repo: Some(repo_key),
                ..Default::default()
            })
            .with_k(self.config.memory_k);
        let memory = match ctx.recall(&query).await {
            Ok(hits) => hits,
            Err(e) if degradable(&e) => {
                gaps.push(format!("memory: {}", ctx.redact(&e.to_string())));
                Vec::new()
            }
            Err(e) => return Err(e),
        };

        // The model picks what to read; an unavailable model leaves the hotspots to read.
        let user = format!(
            "{}\nRepository files:\n{}\n\nMost changed files in the last {} days: {}\n\nPhase: recon. Which files must \
             you read to analyse this (at most {}, most relevant first)? Optionally up to 4 literal search terms.\n\
             Shape: {{\"files\": [\"path\"], \"search\": [\"term\"]}}",
            brief(ctx, ask),
            tree.join("\n"),
            self.config.churn_days,
            churn
                .iter()
                .map(|c| format!("{} ({})", c.path, c.commits))
                .collect::<Vec<_>>()
                .join(", "),
            self.config.max_read_files
        );
        let schema = json!({
            "type": "object", "additionalProperties": false, "required": ["files", "search"],
            "properties": {
                "files": { "type": "array", "items": { "type": "string" } },
                "search": { "type": "array", "items": { "type": "string" } }
            }
        });
        let recon = match ask_json::<Recon>(ctx, "analysis_recon", request(user, "recon", schema, 600)).await {
            Ok(recon) => recon,
            Err(e) if degradable(&e) => {
                gaps.push(format!("model (recon): {}", ctx.redact(&e.to_string())));
                Recon {
                    files: churn.iter().map(|c| c.path.clone()).collect(),
                    search: Vec::new(),
                }
            }
            Err(e) => return Err(e),
        };
        let known: HashSet<&String> = tree.iter().collect();
        let mut files = Vec::new();
        for path in recon
            .files
            .iter()
            .filter(|f| known.contains(f))
            .take(self.config.max_read_files)
        {
            if let Some(content) = self.read(ctx, &worktree, path, &mut budget).await {
                files.push((path.clone(), content));
            }
        }
        let mut hits = Vec::new();
        for term in recon.search.iter().filter(|t| t.trim().len() >= 3).take(4) {
            hits.extend(ctx.search_files(&worktree, term, 15).await?);
        }
        Ok(Evidence {
            worktree,
            tree,
            manifests,
            churn,
            files,
            hits,
            memory,
            gaps,
        })
    }

    async fn report(&self, ctx: &mut RunContext, ask: &str, e: &Evidence) -> Result<Report> {
        let mut user = brief(ctx, ask);
        user.push_str(&format!("\nThe repository has {} files listed.\n", e.tree.len()));
        if !e.churn.is_empty() {
            user.push_str(&format!(
                "\nGit churn, last {} days (commits per file):\n",
                self.config.churn_days
            ));
            for c in &e.churn {
                user.push_str(&format!("{} {}\n", c.commits, c.path));
            }
        }
        for (path, content) in e.manifests.iter().chain(&e.files) {
            user.push_str(&format!("\n=== {path} ===\n{content}\n=== end {path} ===\n"));
        }
        if !e.hits.is_empty() {
            user.push_str("\nSearch hits:\n");
            for h in &e.hits {
                user.push_str(&format!("{}:{}: {}\n", h.path, h.line, h.text));
            }
        }
        if !e.memory.is_empty() {
            user.push_str("\nPrior work:\n");
            for hit in &e.memory {
                user.push_str(&format!("- {}\n", truncate(&hit.record.text.replace('\n', " "), 300)));
            }
        }
        user.push_str(
            "\nPhase: report. `summary`: three sentences at most. `risks`: what could break or slow this work, each \
             with severity critical/high/medium/low and the files involved. `hotspots`: files that are risky to touch \
             (churn, size, coupling) and why. `dependency_impact`: which dependencies, modules or consumers this \
             affects. `recommendations`: concrete next steps, safest first. `open_questions`: what a human must \
             answer.",
        );
        let strings = json!({ "type": "array", "items": { "type": "string" } });
        let schema = json!({
            "type": "object", "additionalProperties": false,
            "required": ["summary", "risks", "hotspots", "dependency_impact", "recommendations", "open_questions"],
            "properties": {
                "summary": { "type": "string" },
                "risks": { "type": "array", "items": {
                    "type": "object", "additionalProperties": false, "required": ["severity", "title", "detail", "files"],
                    "properties": { "severity": { "type": "string" }, "title": { "type": "string" }, "detail": { "type": "string" }, "files": strings }
                }},
                "hotspots": { "type": "array", "items": {
                    "type": "object", "additionalProperties": false, "required": ["path", "why"],
                    "properties": { "path": { "type": "string" }, "why": { "type": "string" } }
                }},
                "dependency_impact": strings,
                "recommendations": strings,
                "open_questions": strings
            }
        });
        match ask_json::<Report>(ctx, "analysis_report", request(user, "analysis", schema, 3_000)).await {
            Ok(report) => Ok(validate(report, &e.tree)),
            Err(err) if degradable(&err) => {
                let mut report = from_evidence(e);
                report.recommendations.push(format!(
                    "Re-run when the model is available ({})",
                    ctx.redact(&err.to_string())
                ));
                Ok(report)
            }
            Err(err) => Err(err),
        }
    }
}

/// Keeps only files that exist; normalises and sorts severities.
pub fn validate(mut report: Report, tree: &[String]) -> Report {
    let known: HashSet<&str> = tree.iter().map(String::as_str).collect();
    let mut dropped = 0;
    for risk in &mut report.risks {
        risk.severity = normalize_severity(&risk.severity);
        let before = risk.files.len();
        risk.files.retain(|f| known.contains(f.as_str()));
        dropped += before - risk.files.len();
    }
    report.risks.retain(|r| !r.title.trim().is_empty());
    report.risks.sort_by_key(|r| severity_rank(&r.severity));
    let before = report.hotspots.len();
    report.hotspots.retain(|h| known.contains(h.path.as_str()));
    dropped += before - report.hotspots.len();
    report.dropped_references = dropped;
    report
}

/// The report without a model: churn hotspots and manifests, plainly labelled.
fn from_evidence(e: &Evidence) -> Report {
    Report {
        summary: format!(
            "Evidence-only report: the model was unavailable. The repository lists {} files; {} changed in recent \
             history.",
            e.tree.len(),
            e.churn.len()
        ),
        hotspots: e
            .churn
            .iter()
            .take(8)
            .map(|c| Hotspot {
                path: c.path.clone(),
                why: format!("changed in {} commit(s) recently", c.commits),
            })
            .collect(),
        dependency_impact: e
            .manifests
            .iter()
            .map(|(p, _)| format!("dependencies declared in `{p}`"))
            .collect(),
        from_evidence_only: true,
        ..Default::default()
    }
}

pub fn to_markdown(key: &str, report: &Report, e_gaps: &[String]) -> String {
    let mut out = format!("# Analysis: {key}\n\n{}\n", report.summary.trim());
    out.push_str("\n## Risks\n");
    if report.risks.is_empty() {
        out.push_str("None identified.\n");
    }
    for r in &report.risks {
        let files = if r.files.is_empty() {
            String::new()
        } else {
            format!(
                " ({})",
                r.files.iter().map(|f| format!("`{f}`")).collect::<Vec<_>>().join(", ")
            )
        };
        out.push_str(&format!(
            "- **[{}] {}**{files}: {}\n",
            r.severity,
            r.title.trim(),
            r.detail.trim()
        ));
    }
    let section = |out: &mut String, title: &str, items: &[String]| {
        if !items.is_empty() {
            out.push_str(&format!("\n## {title}\n"));
            for i in items {
                out.push_str(&format!("- {}\n", i.trim()));
            }
        }
    };
    if !report.hotspots.is_empty() {
        out.push_str("\n## Hotspots\n");
        for h in &report.hotspots {
            out.push_str(&format!("- `{}`: {}\n", h.path, h.why.trim()));
        }
    }
    section(&mut out, "Dependency impact", &report.dependency_impact);
    section(&mut out, "Recommendations", &report.recommendations);
    section(&mut out, "Open questions", &report.open_questions);
    section(&mut out, "Not checked", e_gaps);
    if report.dropped_references > 0 {
        out.push_str(&format!(
            "\n_{} file reference(s) that do not exist in the repository were removed._\n",
            report.dropped_references
        ));
    }
    out
}

#[async_trait]
impl AgentMode for AnalysisMode {
    fn kind(&self) -> ModeKind {
        ModeKind::Analysis
    }

    async fn preflight(&self, ctx: &RunContext) -> Result<()> {
        check_reply_target(self.kind(), ctx.run())?;
        ctx.repo().map(|_| ())
    }

    async fn execute(&self, ctx: &mut RunContext) -> Result<ModeOutcome> {
        let ask = ask_of(ctx);
        let evidence = match self.gather(ctx, &ask).await {
            Ok(e) => e,
            Err(RoninError::Escalation(escalation)) => {
                return blocked_outcome(ctx, *escalation, ask, Vec::new(), Vec::new()).await;
            }
            Err(e) => return Err(e),
        };
        let report = self.report(ctx, &ask, &evidence).await?;
        let key = ctx.task().key().to_string();
        let markdown = ctx.redact(&to_markdown(&key, &report, &evidence.gaps));
        ctx.emit_artifact(
            ArtifactKind::AnalysisReport,
            "analysis.md",
            ArtifactContent::Text { body: markdown },
        )
        .await?;
        ctx.emit_artifact(
            ArtifactKind::Other,
            "analysis.json",
            ArtifactContent::Json {
                value: json!({ "report": report, "gaps": evidence.gaps, "files_read": evidence.files.iter().map(|(p, _)| p).collect::<Vec<_>>() }),
            },
        )
        .await?;

        let count = |s: &str| report.risks.iter().filter(|r| r.severity == s).count();
        let mut done = vec![format!(
            "Analysed {} of {} files, {} manifest(s) and {} days of history",
            evidence.files.len(),
            evidence.tree.len(),
            evidence.manifests.len(),
            self.config.churn_days
        )];
        done.push(format!(
            "Found {} risk(s): {} critical, {} high, {} medium, {} low; {} hotspot(s)",
            report.risks.len(),
            count("critical"),
            count("high"),
            count("medium"),
            count("low"),
            report.hotspots.len()
        ));
        let mut proof: Vec<String> = evidence.files.iter().map(|(p, _)| format!("read `{p}`")).collect();
        proof.extend(evidence.manifests.iter().map(|(p, _)| format!("manifest `{p}`")));
        proof.push(format!("worktree branch `{}`", evidence.worktree.branch));
        proof.push(format!("run {}", ctx.run().id));
        let mut risks: Vec<String> = report
            .risks
            .iter()
            .take(5)
            .map(|r| format!("[{}] {}", r.severity, r.title.trim()))
            .collect();
        risks.extend(
            report
                .open_questions
                .iter()
                .take(3)
                .map(|q| format!("Question: {}", q.trim())),
        );
        risks.extend(evidence.gaps.iter().map(|g| format!("Not checked: {g}")));
        if report.from_evidence_only {
            risks.push("The model was unavailable: this report is built from evidence only".into());
        }
        let card = StatusCard {
            ask: ask.clone(),
            done,
            proof,
            risks,
            next: report.recommendations.first().map_or_else(
                || "Read analysis.md and decide how to proceed".to_string(),
                |r| r.trim().to_string(),
            ),
        };
        let card = crate::util::redact_card(ctx, card);

        let mut record = MemoryRecord::new(
            MemoryKind::Document,
            format!(
                "Analysis of {key}: {} Top risks: {}",
                report.summary.trim(),
                card.risks.join("; ")
            ),
        );
        record.metadata.repo = Some(evidence.worktree.repo.key().to_string());
        record.metadata.task_key = Some(key.clone());
        record.metadata.task_id = Some(ctx.task().id);
        record.metadata.run_id = Some(ctx.run().id);
        record.metadata.tags = vec!["ronin".into(), "analysis".into()];
        record.text = ctx.redact(&record.text);
        if let Err(e) = ctx.remember(vec![record]).await
            && !degradable(&e)
        {
            return Err(e);
        }

        if let Some(target) = ctx.run().reply_to.clone() {
            draft_card(ctx, &target, format!("Analysis: {key}"), &card.to_string()).await?;
        }
        let lessons = ctx.redact(&format!(
            "{key} analysis: {} {}",
            report.summary.trim(),
            report.risks.first().map_or_else(
                || "No risks were found.".to_string(),
                |r| format!("Top risk: {}.", r.title.trim())
            )
        ));
        Ok(ModeOutcome::success(card, lessons))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validation_drops_invented_files_and_sorts_risks() {
        let tree = vec!["src/lib.rs".to_string(), "Cargo.toml".to_string()];
        let report = Report {
            risks: vec![
                Risk {
                    severity: "Minor".into(),
                    title: "naming".into(),
                    files: vec!["src/lib.rs".into()],
                    ..Default::default()
                },
                Risk {
                    severity: "BLOCKER".into(),
                    title: "no tests".into(),
                    files: vec!["src/ghost.rs".into(), "src/lib.rs".into()],
                    ..Default::default()
                },
            ],
            hotspots: vec![
                Hotspot {
                    path: "src/lib.rs".into(),
                    why: "churn".into(),
                },
                Hotspot {
                    path: "src/imagined.rs".into(),
                    why: "?".into(),
                },
            ],
            ..Default::default()
        };
        let report = validate(report, &tree);
        assert_eq!(report.risks[0].severity, "critical");
        assert_eq!(report.risks[0].files, vec!["src/lib.rs"]);
        assert_eq!(report.risks[1].severity, "low");
        assert_eq!(report.hotspots.len(), 1);
        assert_eq!(report.dropped_references, 2);
        let md = to_markdown("PROJ-1", &report, &["memory: down".into()]);
        assert!(md.contains("- **[critical] no tests** (`src/lib.rs`)"));
        assert!(md.contains("## Not checked\n- memory: down"));
        assert!(md.contains("2 file reference(s)"));
    }
}
