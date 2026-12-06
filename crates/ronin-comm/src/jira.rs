//! `JiraComments`: drafts for a comment on a Jira issue, posted once the send gate releases them.
//! Triage drafts its classification here; any mode can reply on the ticket that asked.
//!
//! Addresses: the issue key, `PROJ-42`. Cloud gets REST v3 with the text as an Atlassian
//! Document (paragraphs, bullet lists, line breaks); Data Center gets REST v2 with plain text.

use std::sync::LazyLock;

use async_trait::async_trait;
use regex::Regex;
use ronin_core::draft::{ChannelKind, Draft};
use ronin_core::policy::ApprovedDraft;
use ronin_core::secret::Secret;
use ronin_core::traits::comm::{CommChannel, OutboundMessage, SentReceipt};
use ronin_core::{Result, RoninError};
use ronin_http::{Auth, HttpClient, HttpConfig, is_status};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

/// Jira's comment limit is 32,767 characters.
pub const MAX_COMMENT_CHARS: usize = 30_000;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct JiraCommentsConfig {
    pub base_url: String,
    /// Cloud (`*.atlassian.net`, REST v3) or Data Center (REST v2).
    pub cloud: bool,
    /// Cloud: the account the API token belongs to. Data Center: unset for a bearer PAT.
    pub email: Option<String>,
    pub http: HttpConfig,
}

impl Default for JiraCommentsConfig {
    fn default() -> Self {
        Self {
            base_url: String::new(),
            cloud: true,
            email: None,
            http: HttpConfig::default(),
        }
    }
}

static KEY: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[A-Z][A-Z0-9_]{0,49}-[1-9][0-9]{0,9}$").expect("valid regex"));

/// Checks `PROJ-42` syntax.
pub fn parse_key(address: &str) -> Result<String> {
    let key = address.trim().to_ascii_uppercase();
    if KEY.is_match(&key) {
        Ok(key)
    } else {
        Err(RoninError::invalid_input(format!(
            "jira comment address `{}`: expected an issue key like PROJ-42",
            address.trim()
        )))
    }
}

pub struct JiraComments {
    api: HttpClient,
    cloud: bool,
}

#[derive(Debug, Deserialize)]
struct JiraComment {
    id: String,
}

impl JiraComments {
    pub fn new(config: JiraCommentsConfig, token: Secret) -> Result<Self> {
        if config.base_url.trim().is_empty() {
            return Err(RoninError::Config("jira: `base_url` is required".into()));
        }
        let auth = match (
            config.cloud,
            config.email.as_deref().map(str::trim).filter(|e| !e.is_empty()),
        ) {
            (_, Some(user)) => Auth::Basic {
                user: user.to_string(),
                password: token,
            },
            (false, None) => Auth::Bearer(token),
            (true, None) => {
                return Err(RoninError::Config(
                    "jira cloud: set `email`, the account the API token belongs to".into(),
                ));
            }
        };
        let api = HttpClient::new("jira", &config.base_url, auth, config.http)?;
        Ok(Self {
            api,
            cloud: config.cloud,
        })
    }
}

/// The comment text: the subject as a first line, then the body.
pub fn comment_text(subject: Option<&str>, body: &str) -> String {
    let text = match subject.map(str::trim).filter(|s| !s.is_empty()) {
        Some(subject) => format!("{subject}\n\n{body}"),
        None => body.to_string(),
    };
    match text.char_indices().nth(MAX_COMMENT_CHARS) {
        Some((i, _)) => format!(
            "{}\n\n(truncated by Ronin: the full text is in the run's artifacts)",
            &text[..i]
        ),
        None => text,
    }
}

/// Plain text → Atlassian Document Format: blank lines separate paragraphs, `- `/`* `/`• ` lines
/// become bullet lists, other line breaks are kept as hard breaks.
pub fn to_adf(text: &str) -> Value {
    let mut content = Vec::new();
    for block in text
        .split("\n\n")
        .map(|b| b.trim_matches('\n'))
        .filter(|b| !b.trim().is_empty())
    {
        let lines: Vec<&str> = block.lines().collect();
        let bullet = |l: &str| {
            let t = l.trim_start();
            ["- ", "* ", "• "]
                .iter()
                .find_map(|p| t.strip_prefix(p))
                .map(str::to_string)
        };
        if lines.iter().all(|l| bullet(l).is_some()) {
            let items: Vec<Value> = lines
                .iter()
                .filter_map(|l| bullet(l))
                .map(|item| json!({ "type": "listItem", "content": [paragraph(&[item.as_str()])] }))
                .collect();
            content.push(json!({ "type": "bulletList", "content": items }));
        } else {
            content.push(paragraph(&lines));
        }
    }
    json!({ "type": "doc", "version": 1, "content": content })
}

fn paragraph(lines: &[&str]) -> Value {
    let mut nodes = Vec::new();
    for (i, line) in lines.iter().enumerate() {
        if i > 0 {
            nodes.push(json!({ "type": "hardBreak" }));
        }
        if !line.is_empty() {
            nodes.push(json!({ "type": "text", "text": line }));
        }
    }
    json!({ "type": "paragraph", "content": nodes })
}

#[async_trait]
impl CommChannel for JiraComments {
    fn kind(&self) -> ChannelKind {
        ChannelKind::JiraComment
    }

    fn compose(&self, mut message: OutboundMessage) -> Result<Draft> {
        message.address = parse_key(&message.address)?;
        message.body = comment_text(message.subject.as_deref(), &message.body);
        message.subject = None;
        Draft::from_message(ChannelKind::JiraComment, message)
    }

    async fn send(&self, draft: &ApprovedDraft) -> Result<SentReceipt> {
        let draft = draft.draft();
        let key = parse_key(&draft.target.address)?;
        let text = comment_text(draft.subject.as_deref(), &draft.body);
        let (path, body) = if self.cloud {
            (
                format!("rest/api/3/issue/{key}/comment"),
                json!({ "body": to_adf(&text) }),
            )
        } else {
            (format!("rest/api/2/issue/{key}/comment"), json!({ "body": text }))
        };
        let comment: JiraComment = self.api.post(&path, &body).await.map_err(|e| {
            if is_status(&e, 404) {
                RoninError::not_found("jira issue", key.clone())
            } else {
                e
            }
        })?;
        let mut receipt = SentReceipt::new(ChannelKind::JiraComment, format!("{key}:{}", comment.id));
        receipt.url = self
            .api
            .url(&format!("browse/{key}"))
            .ok()
            .map(|u| format!("{u}?focusedCommentId={}", comment.id));
        Ok(receipt)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keys_are_checked() {
        assert_eq!(parse_key(" proj-42 ").unwrap(), "PROJ-42");
        for bad in ["PROJ", "42", "PROJ-0", "PROJ-42/x", "../PROJ-1"] {
            assert!(parse_key(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn text_becomes_adf() {
        let doc = to_adf("Triage: bug, high\nsecond line\n\n- label: auth\n- estimate: 3\n\nDone.");
        let content = doc["content"].as_array().unwrap();
        assert_eq!(content.len(), 3);
        assert_eq!(content[0]["type"], "paragraph");
        assert_eq!(content[0]["content"][1]["type"], "hardBreak");
        assert_eq!(content[1]["type"], "bulletList");
        assert_eq!(
            content[1]["content"][1]["content"][0]["content"][0]["text"],
            "estimate: 3"
        );
        assert_eq!(content[2]["content"][0]["text"], "Done.");
    }
}
