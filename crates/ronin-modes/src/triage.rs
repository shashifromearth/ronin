//! Triage: classify, label, estimate and route. Never assigns or closes: trackers are read-only
//! to Ronin, and the proposal is a comment draft a human releases.
//!
//! 1. Evidence: the ticket as the tracker has it now, the labels already in use (so the model
//!    picks from the team's vocabulary), likely duplicates found by title overlap among pulled
//!    tickets, the configured routes, and memory of similar work.
//! 2. One model call for the proposal, as JSON.
//! 3. Validation in plain code: kind and priority must parse, duplicates must be real candidates,
//!    a route must be a configured one, an estimate snaps to the Fibonacci scale, new labels are
//!    marked as new.
//! 4. The proposal as an artifact, a comment draft on the ticket where a comment channel exists
//!    (Jira, GitHub), the card, and a draft to the reply target.

use std::collections::{BTreeMap, HashSet};

use async_trait::async_trait;
use ronin_core::artifact::{ArtifactContent, ArtifactKind};
use ronin_core::context::RunContext;
use ronin_core::draft::{ChannelKind, DraftTarget};
use ronin_core::memory::{MetadataFilter, RecallQuery};
use ronin_core::mode::ModeKind;
use ronin_core::report::StatusCard;
use ronin_core::task::{Priority, Task, TaskKind, TrackerKind};
use ronin_core::traits::llm::{ChatMessage, ChatRequest, ResponseFormat};
use ronin_core::traits::mode::{AgentMode, ModeOutcome};
use ronin_core::traits::store::TaskFilter;
use ronin_core::{Result, RoninError};
use serde::{Deserialize, Serialize};
use serde_json::json;

use crate::util::{ask_json, blocked_outcome, check_reply_target, degradable, draft_card, redact_card, truncate};

/// A team or queue tickets can be routed to.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Route {
    pub name: String,
    /// What the team owns, in words the model can match a ticket against.
    pub owns: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct TriageConfig {
    /// Without routes, Triage suggests an area in words but routes nowhere.
    pub routes: Vec<Route>,
    /// Pulled tickets compared for duplicates.
    pub duplicate_scan: usize,
    /// Title overlap (Jaccard over words) for a duplicate candidate.
    pub duplicate_threshold_pct: u32,
}

impl Default for TriageConfig {
    fn default() -> Self {
        Self {
            routes: Vec::new(),
            duplicate_scan: 500,
            duplicate_threshold_pct: 35,
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct TriageMode {
    config: TriageConfig,
}

impl TriageMode {
    pub fn new() -> Self {
        Self::default()
    }

    #[must_use]
    pub fn with_config(mut self, config: TriageConfig) -> Self {
        self.config = config;
        self
    }
}

pub const FIBONACCI: &[u32] = &[1, 2, 3, 5, 8, 13, 21];

const SYSTEM: &str = "You are Ronin, a senior software engineer, in Triage mode: classify, label, estimate and \
route the ticket. You never assign or close anything; a human decides. Prefer the team's existing labels. Estimate \
in story points (1, 2, 3, 5, 8, 13, 21) and say how confident you are. Only call a ticket a duplicate when a \
candidate clearly describes the same problem. List what is missing for someone to start work. Reply with JSON \
only, matching the requested shape.";

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Estimate {
    pub points: u32,
    pub confidence: String,
    pub rationale: String,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Duplicate {
    pub key: String,
    pub why: String,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Proposal {
    pub summary: String,
    pub kind: String,
    pub priority: String,
    pub priority_reason: String,
    pub labels: Vec<String>,
    pub estimate: Estimate,
    pub route: String,
    pub route_reason: String,
    pub duplicates: Vec<Duplicate>,
    pub missing_info: Vec<String>,
    /// Filled in by validation.
    #[serde(skip_deserializing)]
    pub new_labels: Vec<String>,
}

fn words(text: &str) -> HashSet<String> {
    text.split(|c: char| !c.is_alphanumeric())
        .filter(|w| w.len() > 2)
        .map(str::to_lowercase)
        .collect()
}

/// Jaccard overlap of title words, in percent.
pub fn overlap_pct(a: &str, b: &str) -> u32 {
    let (a, b) = (words(a), words(b));
    let union = a.union(&b).count();
    if union == 0 {
        return 0;
    }
    (a.intersection(&b).count() * 100 / union) as u32
}

/// Open tickets whose titles overlap this one's, best first, at most five.
pub fn duplicate_candidates(task: &Task, others: &[Task], threshold: u32) -> Vec<(Task, u32)> {
    let mut found: Vec<(Task, u32)> = others
        .iter()
        .filter(|o| o.key() != task.key() && !o.status.is_terminal())
        .map(|o| (o.clone(), overlap_pct(&task.title, &o.title)))
        .filter(|(_, score)| *score >= threshold)
        .collect();
    found.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.key().cmp(b.0.key())));
    found.truncate(5);
    found
}

/// Labels in use across pulled tickets, most used first.
fn vocabulary(others: &[Task]) -> Vec<String> {
    let mut counts: BTreeMap<String, usize> = BTreeMap::new();
    for t in others {
        for l in &t.labels {
            *counts.entry(l.to_lowercase()).or_default() += 1;
        }
    }
    let mut labels: Vec<(String, usize)> = counts.into_iter().collect();
    labels.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    labels.into_iter().take(40).map(|(l, _)| l).collect()
}

fn snap(points: u32) -> u32 {
    *FIBONACCI
        .iter()
        .min_by_key(|f| (i64::from(**f) - i64::from(points)).abs())
        .expect("non-empty scale")
}

/// Keeps the proposal inside what the evidence and configuration allow.
pub fn validate(
    mut p: Proposal,
    candidates: &[(Task, u32)],
    vocabulary: &[String],
    routes: &[Route],
    current: &Task,
) -> Proposal {
    if p.kind.parse::<TaskKind>().is_err() {
        p.kind = current.kind.to_string();
    }
    if p.priority.parse::<Priority>().is_err() {
        p.priority = current.priority.to_string();
    }
    let keys: HashSet<&str> = candidates.iter().map(|(t, _)| t.key()).collect();
    p.duplicates.retain(|d| keys.contains(d.key.trim()));
    if !routes.is_empty() {
        match routes.iter().find(|r| r.name.eq_ignore_ascii_case(p.route.trim())) {
            Some(route) => p.route = route.name.clone(),
            None => {
                p.route_reason = format!("no configured route matched `{}`", p.route.trim());
                p.route = String::new();
            }
        }
    }
    p.estimate.points = if p.estimate.points == 0 {
        0
    } else {
        snap(p.estimate.points)
    };
    p.estimate.confidence = match p.estimate.confidence.trim().to_ascii_lowercase().as_str() {
        "high" => "high",
        "medium" => "medium",
        _ => "low",
    }
    .to_string();
    let mut seen = HashSet::new();
    p.labels = p
        .labels
        .iter()
        .map(|l| l.trim().to_lowercase().replace(' ', "-"))
        .filter(|l| !l.is_empty() && seen.insert(l.clone()))
        .take(6)
        .collect();
    let known: HashSet<&str> = vocabulary.iter().map(String::as_str).collect();
    p.new_labels = p
        .labels
        .iter()
        .filter(|l| !known.contains(l.as_str()))
        .cloned()
        .collect();
    p
}

pub fn to_markdown(key: &str, p: &Proposal) -> String {
    let mut out = format!(
        "Ronin triage proposal for {key} (a proposal: Ronin never assigns or closes)\n\n{}\n\n",
        p.summary.trim()
    );
    out.push_str(&format!("- Kind: {}\n", p.kind));
    out.push_str(&format!("- Priority: {} ({})\n", p.priority, p.priority_reason.trim()));
    if !p.labels.is_empty() {
        let labels: Vec<String> = p
            .labels
            .iter()
            .map(|l| {
                if p.new_labels.contains(l) {
                    format!("{l} (new)")
                } else {
                    l.clone()
                }
            })
            .collect();
        out.push_str(&format!("- Labels: {}\n", labels.join(", ")));
    }
    if p.estimate.points > 0 {
        out.push_str(&format!(
            "- Estimate: {} point(s), {} confidence: {}\n",
            p.estimate.points,
            p.estimate.confidence,
            p.estimate.rationale.trim()
        ));
    }
    if !p.route.is_empty() {
        out.push_str(&format!("- Route: {} ({})\n", p.route, p.route_reason.trim()));
    } else if !p.route_reason.trim().is_empty() {
        out.push_str(&format!("- Route: none ({})\n", p.route_reason.trim()));
    }
    for d in &p.duplicates {
        out.push_str(&format!("- Possible duplicate of {}: {}\n", d.key.trim(), d.why.trim()));
    }
    if !p.missing_info.is_empty() {
        out.push_str("\nMissing before work can start:\n");
        for m in &p.missing_info {
            out.push_str(&format!("- {}\n", m.trim()));
        }
    }
    out
}

/// Where a comment on this ticket goes, if Ronin has a channel for that tracker.
fn ticket_comment_target(task: &Task) -> Option<DraftTarget> {
    match task.external.tracker {
        TrackerKind::Jira => Some(DraftTarget::new(ChannelKind::JiraComment, task.key())),
        // GitHub issue keys are `owner/name#17`: the PR/issue comment address.
        TrackerKind::GitHub => Some(DraftTarget::new(ChannelKind::PrComment, task.key())),
        TrackerKind::AzureDevOps | TrackerKind::Linear => None,
    }
}

fn ask_of(ctx: &RunContext) -> String {
    ctx.run()
        .ask
        .clone()
        .unwrap_or_else(|| format!("Triage {}: {}", ctx.task().key(), ctx.task().title))
}

impl TriageMode {
    async fn triage(&self, ctx: &mut RunContext, ask: &str) -> Result<ModeOutcome> {
        let mut gaps = Vec::new();
        let live = match ctx.tracker().await {
            Ok(tracker) => tracker.get(ctx.task().key()).await,
            Err(e) => Err(e),
        };
        let task = match live {
            Ok(task) => task,
            Err(e) if degradable(&e) => {
                gaps.push(format!("tracker: {}", ctx.redact(&e.to_string())));
                ctx.task().clone()
            }
            Err(e) => return Err(e),
        };
        let others = match ctx
            .services()
            .store
            .list_tasks(&TaskFilter {
                tracker: Some(task.external.tracker),
                limit: Some(self.config.duplicate_scan),
                ..Default::default()
            })
            .await
        {
            Ok(others) => others,
            Err(e) if degradable(&e) => {
                gaps.push(format!("pulled tickets: {}", ctx.redact(&e.to_string())));
                Vec::new()
            }
            Err(e) => return Err(e),
        };
        let candidates = duplicate_candidates(&task, &others, self.config.duplicate_threshold_pct);
        let labels = vocabulary(&others);
        let memory = match ctx
            .recall(
                &RecallQuery::new(format!("{} {}", task.title, truncate(&task.description, 300)))
                    .with_filter(MetadataFilter::default())
                    .with_k(5),
            )
            .await
        {
            Ok(hits) => hits,
            Err(e) if degradable(&e) => {
                gaps.push(format!("memory: {}", ctx.redact(&e.to_string())));
                Vec::new()
            }
            Err(e) => return Err(e),
        };

        let mut user = format!(
            "Ticket {} ({}, priority {}, status {}): {}\nRequest: {ask}\n",
            task.key(),
            task.kind,
            task.priority,
            task.raw_status,
            task.title
        );
        if !task.description.trim().is_empty() {
            user.push_str(&format!("\nDescription:\n{}\n", truncate(&task.description, 4_000)));
        }
        if !task.labels.is_empty() {
            user.push_str(&format!("Current labels: {}\n", task.labels.join(", ")));
        }
        if !task.acceptance_criteria.is_empty() {
            user.push_str("Acceptance criteria:\n");
            for ac in &task.acceptance_criteria {
                user.push_str(&format!("- {ac}\n"));
            }
        }
        user.push_str(&format!(
            "\nLabels the team uses: {}\n",
            if labels.is_empty() {
                "(none seen)".to_string()
            } else {
                labels.join(", ")
            }
        ));
        if !self.config.routes.is_empty() {
            user.push_str("\nRoutes (pick one by name, or empty if none fits):\n");
            for r in &self.config.routes {
                user.push_str(&format!("- {}: {}\n", r.name, r.owns));
            }
        }
        if !candidates.is_empty() {
            user.push_str("\nPossible duplicates (open tickets with similar titles):\n");
            for (t, score) in &candidates {
                user.push_str(&format!(
                    "- {} ({score}% title overlap, {}): {}\n",
                    t.key(),
                    t.status,
                    truncate(&t.title, 160)
                ));
            }
        }
        if !memory.is_empty() {
            user.push_str("\nSimilar past work:\n");
            for hit in &memory {
                user.push_str(&format!("- {}\n", truncate(&hit.record.text.replace('\n', " "), 240)));
            }
        }
        user.push_str(&format!(
            "\nPhase: triage. `kind`: one of {}. `priority`: one of {}. Up to 6 `labels`. `estimate.points` from the \
             scale (0 if it cannot be estimated). `route`: a route name{}. `duplicates`: only keys from the list \
             above. `missing_info`: what someone needs before starting.",
            TaskKind::ALL
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>()
                .join("/"),
            Priority::ALL
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>()
                .join("/"),
            if self.config.routes.is_empty() {
                " (free text: the area of the code or team)"
            } else {
                ""
            }
        ));
        let strings = json!({ "type": "array", "items": { "type": "string" } });
        let schema = json!({
            "type": "object", "additionalProperties": false,
            "required": ["summary", "kind", "priority", "priority_reason", "labels", "estimate", "route", "route_reason", "duplicates", "missing_info"],
            "properties": {
                "summary": { "type": "string" }, "kind": { "type": "string" }, "priority": { "type": "string" },
                "priority_reason": { "type": "string" }, "labels": strings,
                "estimate": { "type": "object", "additionalProperties": false, "required": ["points", "confidence", "rationale"],
                    "properties": { "points": { "type": "integer" }, "confidence": { "type": "string" }, "rationale": { "type": "string" } } },
                "route": { "type": "string" }, "route_reason": { "type": "string" },
                "duplicates": { "type": "array", "items": { "type": "object", "additionalProperties": false, "required": ["key", "why"],
                    "properties": { "key": { "type": "string" }, "why": { "type": "string" } } } },
                "missing_info": strings
            }
        });
        let request = ChatRequest::new(vec![ChatMessage::system(SYSTEM), ChatMessage::user(user)])
            .with_temperature(0.1)
            .with_max_tokens(1_500)
            .with_response_format(ResponseFormat::JsonSchema {
                name: "triage".into(),
                schema,
            });
        let proposal: Proposal = ask_json(ctx, "triage", request).await?;
        let proposal = validate(proposal, &candidates, &labels, &self.config.routes, &task);
        let key = task.key().to_string();
        let body = ctx.redact(&to_markdown(&key, &proposal));
        ctx.emit_artifact(
            ArtifactKind::Document,
            "triage.md",
            ArtifactContent::Text { body: body.clone() },
        )
        .await?;
        ctx.emit_artifact(
            ArtifactKind::Other,
            "triage.json",
            ArtifactContent::Json {
                value: json!({ "proposal": proposal, "candidates": candidates.iter().map(|(t, s)| json!({ "key": t.key(), "overlap_pct": s })).collect::<Vec<_>>(), "gaps": gaps }),
            },
        )
        .await?;

        let mut proof = vec![format!("{} pulled ticket(s) compared for duplicates", others.len())];
        let mut risks: Vec<String> = proposal
            .duplicates
            .iter()
            .map(|d| format!("Possible duplicate of {}", d.key.trim()))
            .collect();
        risks.extend(proposal.missing_info.iter().map(|m| format!("Missing: {}", m.trim())));
        risks.extend(gaps.iter().map(|g| format!("Not checked: {g}")));
        if !proposal.new_labels.is_empty() {
            risks.push(format!(
                "New label(s) the team does not use yet: {}",
                proposal.new_labels.join(", ")
            ));
        }
        let next = match ticket_comment_target(&task) {
            Some(target) if ctx.services().channel(target.channel).is_some() => {
                let id = draft_card(ctx, &target, format!("Triage: {key}"), &body).await?;
                proof.push(format!("draft {id} (comment on {key}, held for approval)"));
                format!(
                    "Check the proposal and release it as a comment on {key}: `ronin drafts approve {id} --send`; apply \
                     the labels and estimate in {} yourself",
                    task.external.tracker
                )
            }
            Some(target) => {
                risks.push(format!(
                    "No `{}` channel is configured: the proposal was not drafted on the ticket",
                    target.channel
                ));
                format!(
                    "Apply the proposal in {} by hand (see triage.md)",
                    task.external.tracker
                )
            }
            None => format!(
                "Apply the proposal in {} by hand (see triage.md); Ronin has no comment channel for it",
                task.external.tracker
            ),
        };
        proof.push(format!("run {}", ctx.run().id));
        let headline = format!(
            "Classified {key}: {} · {} priority{}{}",
            proposal.kind,
            proposal.priority,
            if proposal.estimate.points > 0 {
                format!(
                    " · {} point(s) ({} confidence)",
                    proposal.estimate.points, proposal.estimate.confidence
                )
            } else {
                String::new()
            },
            if proposal.route.is_empty() {
                String::new()
            } else {
                format!(" · route {}", proposal.route)
            }
        );
        let mut done = vec![headline];
        if !proposal.labels.is_empty() {
            done.push(format!("Proposed labels: {}", proposal.labels.join(", ")));
        }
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
            draft_card(ctx, &target, format!("Triage: {key}"), &card.to_string()).await?;
        }
        let lessons = ctx.redact(&format!(
            "{key} triaged as {} with {} priority. {} {}",
            proposal.kind,
            proposal.priority,
            proposal.summary.trim(),
            if proposal.missing_info.is_empty() {
                "Nothing was missing to start.".to_string()
            } else {
                format!("Missing: {}.", proposal.missing_info.join("; "))
            }
        ));
        Ok(ModeOutcome::success(card, lessons))
    }
}

#[async_trait]
impl AgentMode for TriageMode {
    fn kind(&self) -> ModeKind {
        ModeKind::Triage
    }

    async fn preflight(&self, ctx: &RunContext) -> Result<()> {
        check_reply_target(self.kind(), ctx.run())
    }

    async fn execute(&self, ctx: &mut RunContext) -> Result<ModeOutcome> {
        let ask = ask_of(ctx);
        match self.triage(ctx, &ask).await {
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
    use ronin_core::mock::sample_task;

    #[test]
    fn duplicates_are_found_by_title_overlap() {
        let task = sample_task("PROJ-9", "Login rate limit is not enforced");
        let others = vec![
            sample_task("PROJ-1", "Enforce the login rate limit"),
            sample_task("PROJ-2", "Export invoices as PDF"),
            sample_task("PROJ-9", "Login rate limit is not enforced"),
        ];
        let found = duplicate_candidates(&task, &others, 35);
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].0.key(), "PROJ-1");
    }

    #[test]
    fn proposals_stay_inside_the_evidence() {
        let task = sample_task("PROJ-9", "Login rate limit");
        let candidates = vec![(sample_task("PROJ-1", "rate limit"), 50)];
        let routes = vec![Route {
            name: "Identity".into(),
            owns: "login, sessions".into(),
        }];
        let p = Proposal {
            kind: "bug".into(),
            priority: "urgent!!".into(),
            labels: vec!["Auth".into(), "auth".into(), "rate limit".into()],
            estimate: Estimate {
                points: 4,
                confidence: "pretty sure".into(),
                rationale: "small".into(),
            },
            route: "identity".into(),
            duplicates: vec![
                Duplicate {
                    key: "PROJ-1".into(),
                    why: "same".into(),
                },
                Duplicate {
                    key: "PROJ-404".into(),
                    why: "made up".into(),
                },
            ],
            ..Default::default()
        };
        let p = validate(p, &candidates, &["auth".to_string()], &routes, &task);
        assert_eq!(p.kind, "bug");
        assert_eq!(
            p.priority,
            task.priority.to_string(),
            "unparseable priority keeps the current one"
        );
        assert_eq!(p.labels, vec!["auth", "rate-limit"]);
        assert_eq!(p.new_labels, vec!["rate-limit"]);
        assert_eq!(p.estimate.points, 3, "4 snaps to the nearest Fibonacci point");
        assert_eq!(p.estimate.confidence, "low");
        assert_eq!(p.route, "Identity");
        assert_eq!(p.duplicates.len(), 1);
        let md = to_markdown("PROJ-9", &p);
        assert!(md.contains("- Labels: auth, rate-limit (new)"));
        assert!(md.contains("- Possible duplicate of PROJ-1: same"));
    }
}
