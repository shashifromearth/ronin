//! Turning evidence into the status card.
//!
//! The model writes the prose, but under audit: every `answer`/`supporting` statement must cite
//! evidence (`[E2]`). Uncited statements are dropped and counted, and Proof is assembled from the
//! cited evidence itself, so a link in the card always comes from a real source, never from
//! the model. If the model is unavailable or unreadable, the card is built from the evidence and
//! signals alone.

use std::collections::BTreeSet;
use std::sync::LazyLock;

use regex::Regex;
use ronin_core::ids::RunId;
use ronin_core::report::StatusCard;
use ronin_core::traits::llm::{ChatMessage, ChatRequest, ResponseFormat};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::evidence::{EvidencePack, Gathered, Signal, Source};

const MAX_SUPPORTING: usize = 3;
const MAX_RISKS: usize = 6;

static CITATION: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\[\s*(E\d+(?:\s*,\s*E\d+)*)\s*\]").expect("valid regex"));
static ID: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"E\d+").expect("valid regex"));

const SYSTEM: &str = "You are Ronin, a senior software engineer, in StatusReporter mode. \
Answer the status question using only the numbered evidence. Rules:
- Every statement in `answer` and `supporting` cites the evidence it rests on, like [E1] or [E2, E4]. A statement you cannot cite does not belong in the answer.
- Live evidence (tracker, pull request) decides what is true now. Memory and past Ronin runs explain why. When they disagree, trust live state for now and say so in `reconciliation`.
- Missing evidence is a risk, not a guess. Never invent dates, owners, links or numbers.
- Short and factual, like a senior engineer in Slack: no hedging, no emoji, no pleasantries.
Reply with JSON only.";

pub fn schema() -> Value {
    json!({
        "type": "object",
        "additionalProperties": false,
        "required": ["answer", "supporting", "risks", "next", "reconciliation"],
        "properties": {
            "answer": { "type": "string", "description": "One sentence that answers the question, with citations." },
            "supporting": { "type": "array", "items": { "type": "string" }, "maxItems": MAX_SUPPORTING, "description": "Up to three cited facts that back the answer." },
            "risks": { "type": "array", "items": { "type": "string" }, "description": "What could go wrong, what is unknown." },
            "next": { "type": "string", "description": "One recommended action for the human." },
            "reconciliation": { "type": "string", "description": "Which sources you trusted and why, especially where they disagree." }
        }
    })
}

pub fn request(ask: &str, g: &Gathered, pack: &EvidencePack, signals: &[Signal]) -> ChatRequest {
    let mut prompt = format!(
        "Question: {ask}\nTask: {} \"{}\"\n\nEvidence:\n",
        g.task.key(),
        g.task.title
    );
    for e in &pack.items {
        let at =
            e.at.map(|a| format!(", {}", a.format("%Y-%m-%d %H:%M UTC")))
                .unwrap_or_default();
        prompt.push_str(&format!("[{}] ({}{at}) {}\n", e.id, e.source.label(), e.summary));
        if !e.detail.is_empty() {
            for line in e.detail.lines() {
                prompt.push_str(&format!("    {line}\n"));
            }
        }
    }
    if !signals.is_empty() {
        prompt.push_str("\nComputed facts (reliable, already cited):\n");
        for s in signals {
            prompt.push_str(&format!("- {}\n", s.text));
        }
    }
    if !g.gaps.is_empty() {
        prompt.push_str("\nCould not check:\n");
        for gap in &g.gaps {
            prompt.push_str(&format!("- {gap}\n"));
        }
    }
    ChatRequest::new(vec![ChatMessage::system(SYSTEM), ChatMessage::user(prompt)])
        .with_temperature(0.1)
        .with_max_tokens(900)
        .with_response_format(ResponseFormat::JsonSchema {
            name: "status_answer".into(),
            schema: schema(),
        })
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct ModelAnswer {
    pub answer: String,
    pub supporting: Vec<String>,
    pub risks: Vec<String>,
    pub next: String,
    pub reconciliation: String,
}

/// Models wrap JSON in prose or fences now and then; take the outermost object.
pub fn parse(content: &str) -> Option<ModelAnswer> {
    let start = content.find('{')?;
    let end = content.rfind('}')?;
    serde_json::from_str::<ModelAnswer>(content.get(start..=end)?)
        .ok()
        .filter(|a| !a.answer.trim().is_empty())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Author {
    Model,
    /// Built from evidence and signals without the model.
    Evidence,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Answer {
    pub author: Author,
    pub headline: String,
    pub supporting: Vec<String>,
    pub risks: Vec<String>,
    pub next: String,
    pub reconciliation: String,
    /// Model statements removed because they cited nothing real.
    pub dropped: usize,
}

/// The evidence ids a statement cites, if all of them exist.
pub fn citations(text: &str, pack: &EvidencePack) -> Option<BTreeSet<String>> {
    let ids: BTreeSet<String> = CITATION
        .captures_iter(text)
        .flat_map(|c| {
            ID.find_iter(c.get(1).map_or("", |m| m.as_str()))
                .map(|m| m.as_str().to_string())
                .collect::<Vec<_>>()
        })
        .collect();
    (!ids.is_empty() && ids.iter().all(|id| pack.get(id).is_some())).then_some(ids)
}

/// The statement without its `[E#]` citations, for places where evidence ids mean nothing
/// (lessons persisted to memory).
pub fn citations_stripped(text: &str) -> String {
    one_line(&CITATION.replace_all(text, ""))
}

fn one_line(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

pub fn validate(model: ModelAnswer, g: &Gathered, pack: &EvidencePack, signals: &[Signal]) -> Answer {
    let fallback = from_evidence(g, pack, signals);
    let mut dropped = 0;
    let mut keep = |text: &str| {
        let text = one_line(text);
        if citations(&text, pack).is_some() {
            Some(text)
        } else {
            if !text.is_empty() {
                dropped += 1;
            }
            None
        }
    };
    let headline = keep(&model.answer);
    let supporting: Vec<String> = model
        .supporting
        .iter()
        .filter_map(|s| keep(s))
        .take(MAX_SUPPORTING)
        .collect();
    let Some(headline) = headline else {
        // The answer itself was unsupported: keep only the evidence-built card.
        return Answer { dropped, ..fallback };
    };
    Answer {
        author: Author::Model,
        headline,
        supporting,
        risks: model
            .risks
            .iter()
            .map(|r| one_line(r))
            .filter(|r| !r.is_empty())
            .collect(),
        next: Some(one_line(&model.next))
            .filter(|n| !n.is_empty())
            .unwrap_or(fallback.next),
        reconciliation: Some(one_line(&model.reconciliation))
            .filter(|r| !r.is_empty())
            .unwrap_or(fallback.reconciliation),
        dropped,
    }
}

/// The card without a model: the tracker line, the newest PR and the last run, as facts.
pub fn from_evidence(g: &Gathered, pack: &EvidencePack, signals: &[Signal]) -> Answer {
    let t = &g.task;
    let raw = if t.raw_status.is_empty() {
        t.status.as_str()
    } else {
        t.raw_status.as_str()
    };
    let mut headline = format!("{} is {raw} in the tracker [{}]", t.key(), pack.tracker);
    let newest = g.prs.iter().zip(&pack.prs).max_by_key(|(p, _)| p.updated_at);
    if let Some((pr, id)) = newest {
        headline.push_str(&format!(
            "; PR #{} is {} with checks {} [{id}]",
            pr.number, pr.state, pr.checks
        ));
    }
    let mut supporting: Vec<String> = g
        .prs
        .iter()
        .zip(&pack.prs)
        .filter(|(p, _)| newest.is_none_or(|(n, _)| n.number != p.number))
        .map(|(p, id)| format!("PR #{} is {}, review {} [{id}]", p.number, p.state, p.review))
        .collect();
    if let Some((run, id)) = g.runs.iter().zip(&pack.runs).max_by_key(|(r, _)| r.created_at) {
        supporting.push(format!("Last Ronin run was {} ({}) [{id}]", run.state, run.mode));
    }
    supporting.truncate(MAX_SUPPORTING);

    let next = signals
        .iter()
        .find_map(|s| s.next.clone())
        .unwrap_or_else(|| default_next(g));
    Answer {
        author: Author::Evidence,
        headline,
        supporting,
        risks: Vec::new(),
        next,
        reconciliation: reconciliation(g, pack),
        dropped: 0,
    }
}

fn default_next(g: &Gathered) -> String {
    use ronin_core::traits::scm::{ChecksState, PrState};
    if let Some(pr) = g
        .prs
        .iter()
        .find(|p| p.state == PrState::Draft && p.checks == ChecksState::Passing)
    {
        return format!("Review draft PR #{} and mark it ready if it holds up", pr.number);
    }
    if g.task.status.is_terminal() {
        "Nothing to do; the work is closed".into()
    } else {
        "No action needed yet; check back after the next update".into()
    }
}

fn reconciliation(g: &Gathered, pack: &EvidencePack) -> String {
    let history = pack
        .items
        .iter()
        .filter(|e| !e.source.is_live() && e.source != Source::TrackerSnapshot)
        .count();
    let now = if g.task_live {
        "Trusted live tracker and PR state for where things stand"
    } else {
        "Tracker unreachable: the status is Ronin's last pulled copy and may be stale"
    };
    match history {
        0 => format!("{now}; no history in memory or past runs."),
        n => format!("{now}; used {n} memory/run record(s) for background only."),
    }
}

/// Assembles the card. Proof lists every piece of evidence the card cites, then this run.
pub fn card(
    ask: &str,
    answer: &Answer,
    g: &Gathered,
    pack: &EvidencePack,
    signals: &[Signal],
    run_id: RunId,
) -> StatusCard {
    let mut done = vec![answer.headline.clone()];
    done.extend(answer.supporting.iter().cloned());
    done.push(format!("Reconciled: {}", answer.reconciliation));

    let mut risks: Vec<String> = Vec::new();
    let mut add = |r: String| {
        if !risks.iter().any(|x| x.eq_ignore_ascii_case(&r)) {
            risks.push(r);
        }
    };
    signals.iter().for_each(|s| add(s.text.clone()));
    g.gaps.iter().for_each(|gap| add(format!("Could not check: {gap}")));
    answer.risks.iter().for_each(|r| add(r.clone()));
    if answer.dropped > 0 {
        add(format!(
            "Dropped {} uncited statement(s) from the model's draft",
            answer.dropped
        ));
    }
    risks.truncate(MAX_RISKS);

    let mut cited: BTreeSet<String> = BTreeSet::new();
    for text in done.iter().chain(&risks) {
        if let Some(ids) = citations(text, pack) {
            cited.extend(ids);
        }
    }
    let mut proof: Vec<String> = pack
        .items
        .iter()
        .filter(|e| cited.contains(&e.id))
        .map(|e| e.proof_line())
        .collect();
    proof.push(format!("run {run_id}"));

    StatusCard {
        ask: ask.to_string(),
        done,
        proof,
        risks,
        next: answer.next.clone(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::status::evidence::{build, signals as compute_signals};
    use ronin_core::mock::{MockScm, sample_task};
    use ronin_core::task::TaskStatus;
    use ronin_core::traits::scm::{ChecksState, PrState};

    fn setup() -> (Gathered, EvidencePack, Vec<Signal>) {
        let mut task = sample_task("PROJ-42", "Add login rate limit");
        task.status = TaskStatus::InReview;
        task.raw_status = "In Review".into();
        let mut pr = MockScm::pull_request(
            task.repo.as_ref().unwrap(),
            17,
            "ronin/feat/proj-42",
            "feat: rate limit",
            PrState::Draft,
        );
        pr.checks = ChecksState::Failing;
        let g = Gathered {
            task,
            task_live: true,
            prs_checked: true,
            prs: vec![pr],
            runs: Vec::new(),
            memories: Vec::new(),
            gaps: Vec::new(),
        };
        let pack = build(&g);
        let signals = compute_signals(&g, &pack, ronin_core::time::now());
        (g, pack, signals)
    }

    #[test]
    fn citations_must_exist() {
        let (_, pack, _) = setup();
        assert_eq!(citations("in review [E1] with PR [E1, E2]", &pack).unwrap().len(), 2);
        assert!(citations("no citation", &pack).is_none());
        assert!(citations("made up [E9]", &pack).is_none());
    }

    #[test]
    fn drops_uncited_model_claims() {
        let (g, pack, signals) = setup();
        let model = parse(
            "```json\n{\"answer\":\"PROJ-42 is in review; PR #17 is a draft with failing checks [E1][E2]\",\
             \"supporting\":[\"QA signed off yesterday\",\"Acceptance criteria are covered by PR #17 [E2]\"],\
             \"risks\":[\"Friday is tight\"],\"next\":\"Fix the checks\",\"reconciliation\":\"\"}\n```",
        )
        .unwrap();
        let answer = validate(model, &g, &pack, &signals);
        assert_eq!(answer.author, Author::Model);
        assert_eq!(answer.supporting, ["Acceptance criteria are covered by PR #17 [E2]"]);
        assert_eq!(answer.dropped, 1);
        assert!(
            answer.reconciliation.starts_with("Trusted live tracker"),
            "empty reconciliation falls back"
        );

        let card = card("Is PROJ-42 on track?", &answer, &g, &pack, &signals, RunId::new());
        assert!(card.proof[0].starts_with("[E1] PROJ-42"));
        assert!(card.proof[1].starts_with("[E2] PR #17") && card.proof[1].ends_with("/pull/17)"));
        assert!(card.risks.contains(&"PR #17 has failing checks [E2]".to_string()));
        assert!(
            card.risks
                .contains(&"Dropped 1 uncited statement(s) from the model's draft".to_string())
        );
    }

    #[test]
    fn an_uncited_answer_falls_back_to_evidence() {
        let (g, pack, signals) = setup();
        let model = parse(
            r#"{"answer":"Looks good, shipping Friday","supporting":[],"risks":[],"next":"","reconciliation":""}"#,
        )
        .unwrap();
        let answer = validate(model, &g, &pack, &signals);
        assert_eq!(answer.author, Author::Evidence);
        assert_eq!(
            answer.headline,
            "PROJ-42 is In Review in the tracker [E1]; PR #17 is draft with checks failing [E2]"
        );
        assert_eq!(answer.next, "Fix the failing checks on PR #17");
        assert_eq!(answer.dropped, 1);
    }

    #[test]
    fn unreadable_replies_are_rejected() {
        assert!(parse("I think it's fine").is_none());
        assert!(parse(r#"{"answer":"  "}"#).is_none());
    }

    #[test]
    fn prompt_carries_evidence_signals_and_gaps() {
        let (mut g, _, _) = setup();
        g.gaps.push("memory: connection refused".into());
        let pack = build(&g);
        let signals = compute_signals(&g, &pack, ronin_core::time::now());
        let req = request("Is PROJ-42 on track?", &g, &pack, &signals);
        let user = &req.messages[1].content;
        assert!(user.contains("[E1] (tracker, live,") && user.contains("[E2] (pull request, live,"));
        assert!(user.contains("Computed facts (reliable, already cited):\n- PR #17 has failing checks [E2]"));
        assert!(user.contains("Could not check:\n- memory: connection refused"));
        assert!(matches!(req.response_format, ResponseFormat::JsonSchema { .. }));
    }
}
