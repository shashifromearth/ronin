//! Helpers shared by the modes.

use ronin_core::artifact::{ArtifactContent, ArtifactKind};
use ronin_core::context::{RunContext, StepStart};
use ronin_core::draft::{ChannelKind, DraftTarget};
use ronin_core::ids::DraftId;
use ronin_core::mode::{Capability, ModeKind};
use ronin_core::report::{Escalation, EscalationTrigger, StatusCard};
use ronin_core::run::Run;
use ronin_core::traits::comm::OutboundMessage;
use ronin_core::traits::llm::ChatRequest;
use ronin_core::traits::mode::ModeOutcome;
use ronin_core::{Result, RoninError};
use serde::de::DeserializeOwned;
use serde_json::json;

/// One model call as an idempotent step: a resumed run replays the reply instead of paying again.
pub async fn model_call(ctx: &mut RunContext, step: &str, request: ChatRequest) -> Result<String> {
    match ctx.begin_step::<String, _>(step, &request.messages).await? {
        StepStart::Replay(content) => Ok(content),
        StepStart::Run(ticket) => {
            let result = ctx.llm(request).await.map(|r| r.content);
            ctx.finish_step(ticket, result).await
        }
    }
}

/// A model call whose reply must parse as `T`, with one nudge after an unreadable reply.
pub async fn ask_json<T: DeserializeOwned>(ctx: &mut RunContext, name: &str, request: ChatRequest) -> Result<T> {
    let mut request = request;
    for attempt in 0..2 {
        let content = model_call(ctx, &format!("{name}#{attempt}"), request.clone()).await?;
        if let Some(value) = json_object::<T>(&content) {
            return Ok(value);
        }
        request = crate::development::prompts::nudge(request, &content);
    }
    Err(RoninError::provider(
        "llm",
        format!("{name}: the model did not return the requested JSON"),
    ))
}

/// Errors that mean "this source is unavailable" rather than "stop the run".
pub fn degradable(e: &RoninError) -> bool {
    !matches!(
        e,
        RoninError::Cancelled
            | RoninError::BudgetExceeded(_)
            | RoninError::CapabilityDenied { .. }
            | RoninError::PolicyDenied(_)
            | RoninError::Escalation(_)
    )
}

/// Models wrap JSON in prose or code fences now and then; take the outermost object.
pub fn json_object<T: DeserializeOwned>(content: &str) -> Option<T> {
    let start = content.find('{')?;
    let end = content.rfind('}')?;
    serde_json::from_str(content.get(start..=end)?).ok()
}

pub fn truncate(text: &str, max: usize) -> String {
    let text = text.trim();
    match text.char_indices().nth(max) {
        Some((i, _)) => format!("{}…", text[..i].trim_end()),
        None => text.to_string(),
    }
}

/// A reply channel the mode may not draft to is out of contract: stop before spending.
pub fn check_reply_target(mode: ModeKind, run: &Run) -> Result<()> {
    let Some(target) = &run.reply_to else { return Ok(()) };
    let needed = match target.channel {
        ChannelKind::JiraComment | ChannelKind::PrComment => Capability::DraftComment,
        ChannelKind::Slack | ChannelKind::Teams | ChannelKind::Email => Capability::DraftMessage,
    };
    if mode.allows(needed) {
        return Ok(());
    }
    let label = match mode {
        ModeKind::StatusReporter => "StatusReporter".to_string(),
        ModeKind::Development => "Development".to_string(),
        other => other.to_string(),
    };
    Err(RoninError::escalation(
        Escalation::new(
            format!("{label} cannot draft to `{}`", target.channel),
            "a Slack, Teams or email reply target, or a Triage/Review run for comments",
            "checked the reply target against the mode contract",
            "re-queue with a message channel",
        )
        .with_trigger(EscalationTrigger::OutOfContract { capability: needed }),
    ))
}

/// Every line of a card, redacted: cards are built from tickets, diffs and model text, any of
/// which can carry a token.
pub fn redact_card(ctx: &RunContext, card: StatusCard) -> StatusCard {
    let all = |items: Vec<String>| items.into_iter().map(|i| ctx.redact(&i)).collect();
    StatusCard {
        ask: ctx.redact(&card.ask),
        done: all(card.done),
        proof: all(card.proof),
        risks: all(card.risks),
        next: ctx.redact(&card.next),
    }
}

/// The card for a read-only run that stopped to ask: what it did, what blocked, what to do. The
/// escalation is kept as an artifact and drafted to the reply target like any other card.
pub async fn blocked_outcome(
    ctx: &mut RunContext,
    escalation: Escalation,
    ask: String,
    done: Vec<String>,
    mut proof: Vec<String>,
) -> Result<ModeOutcome> {
    proof.push(format!("run {}", ctx.run().id));
    let card = redact_card(
        ctx,
        StatusCard {
            ask,
            done,
            proof,
            risks: vec![escalation.to_string()],
            next: escalation.safest_next.clone(),
        },
    );
    ctx.emit_artifact(
        ArtifactKind::RunLog,
        "blocked.md",
        ArtifactContent::Text {
            body: format!("{escalation}\n\n{card}"),
        },
    )
    .await?;
    if let Some(target) = ctx.run().reply_to.clone() {
        let subject = format!("{}: blocked", ctx.task().key());
        draft_card(ctx, &target, subject, &card.to_string()).await?;
    }
    Ok(ModeOutcome::blocked(escalation, card))
}

/// Drafts a card to the human's reply target as an idempotent step: a resumed run that drafts
/// the same text to the same place reuses the first draft. Still only a draft: the send gate
/// decides whether it leaves.
pub async fn draft_card(ctx: &mut RunContext, target: &DraftTarget, subject: String, body: &str) -> Result<DraftId> {
    match ctx
        .begin_step::<DraftId, _>("reply_draft", &json!({ "target": target, "body": body }))
        .await?
    {
        StepStart::Replay(id) => Ok(id),
        StepStart::Run(ticket) => {
            let message = OutboundMessage::new(&target.address, body).with_subject(subject);
            let result = ctx.draft(target.channel, message).await.map(|d| d.id);
            ctx.finish_step(ticket, result).await
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extracts_fenced_json() {
        let v: serde_json::Value = json_object("Sure!\n```json\n{\"a\": {\"b\": 1}}\n```").unwrap();
        assert_eq!(v["a"]["b"], 1);
        assert!(json_object::<serde_json::Value>("no json here").is_none());
    }
}
