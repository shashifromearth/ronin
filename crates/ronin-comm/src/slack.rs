//! `SlackComm`: drafts for Slack, delivered with `chat.postMessage` once the send gate releases
//! them.
//!
//! * `compose` does all the shaping (Markdown → Slack mrkdwn, address checks, length cap), so the
//!   text a human approves is byte for byte the text that is sent: the approval fingerprint
//!   covers it.
//! * `send` only accepts an `ApprovedDraft`, which only the core send gate can build.
//! * Slack answers HTTP 200 with `"ok": false` for most failures; those become errors with a
//!   hint, never a silent success.
//!
//! Addresses: a channel ID (`C0123ABCD`), `#channel-name`, or a user ID (`U…`) for a DM. Append
//! `@<thread_ts>` to reply in a thread: `#eng@1712345678.000100`.

use std::sync::LazyLock;

use async_trait::async_trait;
use regex::Regex;
use ronin_core::draft::{ChannelKind, Draft};
use ronin_core::policy::ApprovedDraft;
use ronin_core::secret::Secret;
use ronin_core::traits::comm::{CommChannel, OutboundMessage, SentReceipt};
use ronin_core::{Result, RoninError};
use ronin_http::{Auth, HttpClient, HttpConfig};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

/// Long cards are cut here (Slack's own limit is far higher, but nobody reads past this).
pub const MAX_TEXT_CHARS: usize = 12_000;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct SlackConfig {
    pub api_url: String,
    /// Show link previews. Off: status cards link to PRs and tickets, and previews bury them.
    pub unfurl_links: bool,
    pub http: HttpConfig,
}

impl Default for SlackConfig {
    fn default() -> Self {
        Self {
            api_url: "https://slack.com/api".into(),
            unfurl_links: false,
            http: HttpConfig::default(),
        }
    }
}

pub struct SlackComm {
    api: HttpClient,
    config: SlackConfig,
}

/// A parsed address.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SlackAddress {
    pub channel: String,
    pub thread_ts: Option<String>,
}

static CHANNEL: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^(?:#[a-z0-9][a-z0-9._-]{0,79}|[CGDUW][A-Z0-9]{6,})$").expect("valid regex"));
static THREAD_TS: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^\d{9,}\.\d{1,6}$").expect("valid regex"));

impl SlackAddress {
    pub fn parse(address: &str) -> Result<Self> {
        let address = address.trim();
        let (channel, thread_ts) = match address.split_once('@') {
            Some((channel, ts)) => (channel, Some(ts)),
            None => (address, None),
        };
        if !CHANNEL.is_match(channel) {
            return Err(RoninError::invalid_input(format!(
                "slack address `{address}`: expected a channel ID, #channel-name or user ID"
            )));
        }
        if let Some(ts) = thread_ts
            && !THREAD_TS.is_match(ts)
        {
            return Err(RoninError::invalid_input(format!(
                "slack address `{address}`: bad thread timestamp `{ts}`"
            )));
        }
        Ok(Self {
            channel: channel.to_string(),
            thread_ts: thread_ts.map(str::to_string),
        })
    }
}

impl SlackComm {
    pub fn new(config: SlackConfig, bot_token: Secret) -> Result<Self> {
        if !bot_token.expose().starts_with("xoxb-") && !bot_token.expose().starts_with("xoxp-") {
            return Err(RoninError::Config(
                "slack: expected a bot (xoxb-) or user (xoxp-) token; webhooks are not supported".into(),
            ));
        }
        let api = HttpClient::new("slack", &config.api_url, Auth::Bearer(bot_token), config.http.clone())?;
        Ok(Self { api, config })
    }

    async fn call(&self, method: &str, body: &Value) -> Result<Value> {
        let reply: Value = self.api.post(method, body).await?;
        if reply.get("ok").and_then(Value::as_bool) == Some(true) {
            return Ok(reply);
        }
        let code = reply.get("error").and_then(Value::as_str).unwrap_or("unknown_error");
        let hint = match code {
            "not_in_channel" => " (invite the Ronin app to the channel)",
            "channel_not_found" => " (check the address; private channels need the app invited)",
            "invalid_auth" | "not_authed" | "token_revoked" | "account_inactive" => " (check the bot token)",
            "missing_scope" => " (the app needs the chat:write scope)",
            "msg_too_long" => " (shorten the message)",
            _ => "",
        };
        Err(RoninError::Provider {
            provider: "slack".into(),
            message: self.api.redactor().scrub(&format!("{method}: {code}{hint}")),
            status: None,
            retryable: matches!(
                code,
                "ratelimited" | "service_unavailable" | "fatal_error" | "internal_error"
            ),
        })
    }

    pub fn config(&self) -> &SlackConfig {
        &self.config
    }
}

/// The text posted for a draft: a bold subject line, then the body. Deterministic, so what was
/// approved is what is sent.
pub fn message_text(draft: &Draft) -> String {
    match draft.subject.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        Some(subject) => format!("*{}*\n{}", escape(subject), draft.body),
        None => draft.body.clone(),
    }
}

/// Slack treats `&`, `<` and `>` as control characters.
fn escape(text: &str) -> String {
    text.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;")
}

static LINK: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\[([^\]\n]+)\]\((https?://[^)\s]+)\)").expect("valid regex"));
static BOLD: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\*\*([^*\n]+)\*\*").expect("valid regex"));
static HEADING: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^#{1,6}\s+(.+?)\s*#*$").expect("valid regex"));
static BULLET: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^(\s*)[-*+]\s+").expect("valid regex"));

/// Markdown → Slack mrkdwn: headings and `**bold**` become `*bold*`, `[text](url)` becomes
/// `<url|text>`, bullets become `•`. Code blocks pass through untouched (but escaped).
pub fn to_mrkdwn(markdown: &str) -> String {
    let mut out = Vec::new();
    let mut in_code = false;
    for line in markdown.lines() {
        if line.trim_start().starts_with("```") {
            in_code = !in_code;
            out.push(line.trim().to_string());
            continue;
        }
        if in_code {
            out.push(escape(line));
            continue;
        }
        // Links first, from the raw line, so their `<url|text>` is not escaped away.
        let mut converted = String::new();
        let mut last = 0;
        for caps in LINK.captures_iter(line) {
            let m = caps.get(0).expect("match");
            converted.push_str(&escape(&line[last..m.start()]));
            converted.push_str(&format!("<{}|{}>", &caps[2], escape(&caps[1]).replace('|', "¦")));
            last = m.end();
        }
        converted.push_str(&escape(&line[last..]));
        let mut text = BOLD.replace_all(&converted, "*$1*").into_owned();
        if let Some(caps) = HEADING.captures(&text) {
            text = format!("*{}*", caps[1].trim_matches('*'));
        } else {
            text = BULLET.replace(&text, "$1• ").into_owned();
        }
        out.push(text);
    }
    out.join("\n")
}

fn clip(text: &str) -> String {
    match text.char_indices().nth(MAX_TEXT_CHARS) {
        Some((i, _)) => format!(
            "{}\n_(truncated by Ronin: the full card is in the run's artifacts)_",
            &text[..i]
        ),
        None => text.to_string(),
    }
}

#[async_trait]
impl CommChannel for SlackComm {
    fn kind(&self) -> ChannelKind {
        ChannelKind::Slack
    }

    fn compose(&self, mut message: OutboundMessage) -> Result<Draft> {
        SlackAddress::parse(&message.address)?;
        message.body = clip(&to_mrkdwn(&message.body));
        Draft::from_message(ChannelKind::Slack, message)
    }

    async fn send(&self, draft: &ApprovedDraft) -> Result<SentReceipt> {
        let draft = draft.draft();
        let address = SlackAddress::parse(&draft.target.address)?;
        let mut body = json!({
            "channel": address.channel,
            "text": message_text(draft),
            "unfurl_links": self.config.unfurl_links,
            "unfurl_media": false,
        });
        if let Some(ts) = &address.thread_ts {
            body["thread_ts"] = json!(ts);
        }
        let reply = self.call("chat.postMessage", &body).await?;
        let channel = reply
            .get("channel")
            .and_then(Value::as_str)
            .unwrap_or(&address.channel)
            .to_string();
        let ts = reply
            .get("ts")
            .and_then(Value::as_str)
            .ok_or_else(|| RoninError::provider("slack", "chat.postMessage: no message ts in the reply"))?
            .to_string();
        let mut receipt = SentReceipt::new(ChannelKind::Slack, format!("{channel}:{ts}"));
        // Best effort: the message is already out, a missing permalink must not fail the send.
        match self
            .call("chat.getPermalink", &json!({ "channel": channel, "message_ts": ts }))
            .await
        {
            Ok(link) => receipt.url = link.get("permalink").and_then(Value::as_str).map(str::to_string),
            Err(e) => tracing::debug!(error = %e, "no permalink"),
        }
        Ok(receipt)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_addresses() {
        assert_eq!(
            SlackAddress::parse("#eng-status@1712345678.000100").unwrap(),
            SlackAddress {
                channel: "#eng-status".into(),
                thread_ts: Some("1712345678.000100".into())
            }
        );
        assert!(SlackAddress::parse("C0123ABCD").is_ok());
        assert!(SlackAddress::parse("U0123ABCD").is_ok());
        assert!(SlackAddress::parse("eng").is_err());
        assert!(
            SlackAddress::parse("#Eng").is_err(),
            "Slack channel names are lowercase"
        );
        assert!(SlackAddress::parse("#eng@yesterday").is_err());
    }

    #[test]
    fn converts_markdown() {
        let md = "## What\nAdds **rate limits** & <tests>.\n- see [PR #17](https://github.com/acme/api/pull/17)\n```\nlet a = b < c;\n```";
        assert_eq!(
            to_mrkdwn(md),
            "*What*\nAdds *rate limits* &amp; &lt;tests&gt;.\n• see <https://github.com/acme/api/pull/17|PR #17>\n```\nlet a = b &lt; c;\n```"
        );
    }

    #[test]
    fn clips_long_text() {
        let long = "x".repeat(MAX_TEXT_CHARS + 5);
        assert!(clip(&long).ends_with("artifacts)_"));
        assert_eq!(clip("short"), "short");
    }
}
