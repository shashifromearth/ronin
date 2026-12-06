//! StatusReporter: reconcile live state with memory and answer the question. Never speculate
//! beyond evidence.
//!
//! 1. Gather, read-only: the ticket re-fetched from the tracker, PRs that mention it (and PRs the
//!    ticket links to), Ronin's past runs on it, and related memory. A failed source becomes a
//!    named gap in the answer, not a failed run.
//! 2. Number the evidence and compute reconciliation signals (ticket closed but PR open, PR merged
//!    but ticket open, failing checks, blocked runs, silence) in plain code.
//! 3. Ask the model for the prose, cited against the evidence, and audit it (see `answer`).
//! 4. Emit the card and evidence as artifacts and, when the human asked for a channel, a draft.
//!
//! The model call and the draft are idempotent steps: a resumed run replays them for the same
//! evidence instead of paying or drafting twice. Live reads are not: a resumed status run should
//! see the world as it is now.

pub mod answer;
pub mod evidence;

use std::sync::LazyLock;

use async_trait::async_trait;
use regex::Regex;
use ronin_core::artifact::{ArtifactContent, ArtifactKind};
use ronin_core::context::{RunContext, StepStart};
use ronin_core::memory::{MetadataFilter, RecallQuery};
use ronin_core::mode::ModeKind;
use ronin_core::repo::RepoRef;
use ronin_core::report::StatusCard;
use ronin_core::task::TaskLinkKind;
use ronin_core::traits::mode::{AgentMode, ModeOutcome};
use ronin_core::traits::scm::PullRequest;
use ronin_core::traits::store::RunFilter;
use ronin_core::{Result, RoninError};
use serde_json::json;

use crate::util::{check_reply_target, degradable, draft_card};
use answer::{Answer, Author};
use evidence::{EvidencePack, Gathered, Signal};

/// Memory hits considered per question.
const MEMORY_K: usize = 8;
/// Past runs on the same task shown as evidence, newest last.
const PAST_RUNS: usize = 5;

static PR_NUMBER: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)/(?:pull|pulls|pull-requests|merge_requests|pullrequest)/(\d+)").expect("valid regex")
});

#[derive(Debug, Default, Clone, Copy)]
pub struct StatusReporterMode;

impl StatusReporterMode {
    pub fn new() -> Self {
        Self
    }
}

fn ask_of(ctx: &RunContext) -> String {
    ctx.run()
        .ask
        .clone()
        .unwrap_or_else(|| format!("What is the status of {}?", ctx.task().key()))
}

/// PR numbers in the ticket's own links that point at `repo`.
fn linked_pr_numbers(ctx: &RunContext, repo: &RepoRef) -> Vec<u64> {
    let slug = repo.slug().to_lowercase();
    ctx.task()
        .links
        .iter()
        .filter(|l| l.kind == TaskLinkKind::PullRequest && l.url.to_lowercase().contains(&slug))
        .filter_map(|l| PR_NUMBER.captures(&l.url)?.get(1)?.as_str().parse().ok())
        .collect()
}

async fn gather(ctx: &RunContext, ask: &str) -> Result<Gathered> {
    let key = ctx.task().key().to_string();
    let mut gaps = Vec::new();
    let note = |gaps: &mut Vec<String>, what: &str, e: &RoninError| {
        tracing::warn!(source = what, error = %ctx.redact(&e.to_string()), "status source unavailable");
        gaps.push(format!("{what}: {}", ctx.redact(&e.to_string())));
    };

    // Now: the ticket as the tracker has it at this moment.
    let live = match ctx.tracker().await {
        Ok(tracker) => tracker.get(&key).await,
        Err(e) => Err(e),
    };
    let (task, task_live) = match live {
        Ok(task) => (task, true),
        Err(e) if degradable(&e) => {
            note(&mut gaps, "tracker", &e);
            (ctx.task().clone(), false)
        }
        Err(e) => return Err(e),
    };

    // Now: pull requests for the ticket.
    let repo = task.repo.clone().or_else(|| ctx.run().repo.clone());
    let mut prs: Vec<PullRequest> = Vec::new();
    let mut prs_checked = false;
    match &repo {
        None => gaps.push("pull requests: no repository is mapped for this ticket".into()),
        Some(repo) => {
            match ctx.find_pull_requests(repo, &key).await {
                Ok(found) => {
                    prs = found;
                    prs_checked = true;
                }
                Err(e) if degradable(&e) => note(&mut gaps, "pull requests", &e),
                Err(e) => return Err(e),
            }
            for number in linked_pr_numbers(ctx, repo) {
                if prs.iter().any(|p| p.number == number) {
                    continue;
                }
                match ctx.get_pull_request(repo, number).await {
                    Ok(pr) => prs.push(pr),
                    Err(e) if degradable(&e) => note(&mut gaps, &format!("PR #{number}"), &e),
                    Err(e) => return Err(e),
                }
            }
        }
    }
    prs.sort_by_key(|p| std::cmp::Reverse(p.updated_at));

    // Why: Ronin's own past runs on the ticket.
    let current = ctx.run().id;
    let runs = match ctx
        .services()
        .store
        .list_runs(&RunFilter {
            task_id: Some(ctx.run().task_id),
            ..Default::default()
        })
        .await
    {
        Ok(mut runs) => {
            runs.retain(|r| r.id != current);
            let skip = runs.len().saturating_sub(PAST_RUNS);
            runs.split_off(skip)
        }
        Err(e) if degradable(&e) => {
            note(&mut gaps, "past runs", &e);
            Vec::new()
        }
        Err(e) => return Err(e),
    };

    // Why: what memory holds about the ticket.
    let query = RecallQuery::new(format!("{key} {} {ask}", task.title))
        .with_filter(MetadataFilter {
            task_key: Some(key.clone()),
            ..Default::default()
        })
        .with_k(MEMORY_K);
    let memories = match ctx.recall(&query).await {
        Ok(hits) => hits
            .into_iter()
            .filter(|h| h.record.metadata.run_id != Some(current))
            .collect(),
        Err(e) if degradable(&e) => {
            note(&mut gaps, "memory", &e);
            Vec::new()
        }
        Err(e) => return Err(e),
    };

    Ok(Gathered {
        task,
        task_live,
        prs,
        prs_checked,
        runs,
        memories,
        gaps,
    })
}

/// The model's prose, audited; or the evidence-only card when the model is unavailable.
async fn answer(
    ctx: &mut RunContext,
    ask: &str,
    g: &Gathered,
    pack: &EvidencePack,
    signals: &[Signal],
) -> Result<Answer> {
    let request = answer::request(ask, g, pack, signals);
    let reply = match ctx.begin_step::<String, _>("status_answer", &request.messages).await? {
        StepStart::Replay(content) => Ok(content),
        StepStart::Run(ticket) => {
            let result = ctx.llm(request).await.map(|r| r.content);
            ctx.finish_step(ticket, result).await
        }
    };
    let fallback = |risk: String| {
        let mut a = answer::from_evidence(g, pack, signals);
        a.risks.push(risk);
        a
    };
    Ok(match reply {
        Ok(content) => match answer::parse(&content) {
            Some(model) => answer::validate(model, g, pack, signals),
            None => fallback("The model's reply was unreadable; this card is built from evidence only".into()),
        },
        Err(e) if degradable(&e) => fallback(format!(
            "Model unavailable ({}); this card is built from evidence only",
            ctx.redact(&e.to_string())
        )),
        Err(e) => return Err(e),
    })
}

fn lessons(g: &Gathered, answer: &Answer, signals: &[Signal]) -> String {
    let strip = |s: &str| answer::citations_stripped(s);
    let first = format!("{}.", strip(&answer.headline).trim_end_matches('.'));
    let second = format!("{}.", strip(&answer.reconciliation).trim_end_matches('.'));
    let third = match signals.first() {
        Some(s) => format!("Watch: {}.", strip(&s.text).trim_end_matches('.')),
        None if g.gaps.is_empty() => "No open risks were found in the evidence.".to_string(),
        None => format!("Unchecked: {}.", g.gaps.join("; ")),
    };
    format!("{first} {second} {third}")
}

#[async_trait]
impl AgentMode for StatusReporterMode {
    fn kind(&self) -> ModeKind {
        ModeKind::StatusReporter
    }

    /// A reply channel the mode may not write to is out of contract: stop before spending.
    async fn preflight(&self, ctx: &RunContext) -> Result<()> {
        check_reply_target(self.kind(), ctx.run())
    }

    async fn execute(&self, ctx: &mut RunContext) -> Result<ModeOutcome> {
        let ask = ask_of(ctx);
        let gathered = gather(ctx, &ask).await?;
        // Sources are not trusted to be clean: a ticket, PR body or memory can hold a token.
        // Redacting the evidence once keeps it out of the prompt, card, artifacts and lessons.
        let mut pack = evidence::build(&gathered);
        for e in &mut pack.items {
            e.summary = ctx.redact(&e.summary);
            e.detail = ctx.redact(&e.detail);
            e.reference = e.reference.as_deref().map(|r| ctx.redact(r));
        }
        let signals = evidence::signals(&gathered, &pack, ronin_core::time::now());
        let answer = answer(ctx, &ask, &gathered, &pack, &signals).await?;
        let card = redact_card(
            ctx,
            answer::card(&ask, &answer, &gathered, &pack, &signals, ctx.run().id),
        );
        let text = card.to_string();

        let mut log = format!("{text}\n\nEvidence\n");
        for e in &pack.items {
            log.push_str(&format!("{} [{}]\n", e.proof_line(), e.source.label()));
        }
        // The card itself is stored by the scheduler; this is the card with its evidence.
        ctx.emit_artifact(
            ArtifactKind::RunLog,
            "status-evidence.md",
            ArtifactContent::Text { body: log },
        )
        .await?;
        ctx.emit_artifact(
            ArtifactKind::Other,
            "status-evidence.json",
            ArtifactContent::Json {
                value: json!({
                    "ask": ask,
                    "author": answer.author,
                    "dropped_statements": answer.dropped,
                    "task_live": gathered.task_live,
                    "gaps": gathered.gaps,
                    "signals": signals,
                    "evidence": pack.items,
                }),
            },
        )
        .await?;

        if let Some(target) = ctx.run().reply_to.clone() {
            let subject = format!("Status: {}", ctx.task().key());
            draft_card(ctx, &target, subject, &text).await?;
        }

        tracing::info!(
            task = ctx.task().key(),
            author = ?answer.author,
            evidence = pack.items.len(),
            gaps = gathered.gaps.len(),
            model_used = answer.author == Author::Model,
            "status answered"
        );
        let lessons = ctx.redact(&lessons(&gathered, &answer, &signals));
        Ok(ModeOutcome::success(card, lessons))
    }
}

/// Second layer: signals and the ask are built from raw task fields.
fn redact_card(ctx: &RunContext, card: StatusCard) -> StatusCard {
    let all = |items: Vec<String>| items.into_iter().map(|i| ctx.redact(&i)).collect();
    StatusCard {
        ask: ctx.redact(&card.ask),
        done: all(card.done),
        proof: all(card.proof),
        risks: all(card.risks),
        next: ctx.redact(&card.next),
    }
}
