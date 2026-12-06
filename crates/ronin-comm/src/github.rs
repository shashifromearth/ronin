//! `GitHubComments`: drafts for a comment on a GitHub pull request or issue, posted once the send
//! gate releases them. Review drafts its findings here; Triage drafts its proposal on an issue.
//!
//! Addresses: `owner/name#17`. Pull requests and issues share one comment thread on GitHub, so
//! the same address works for both. Comments are plain conversation comments, never a review
//! verdict: Ronin cannot approve or request changes, by contract.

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
use serde_json::json;

/// GitHub refuses comment bodies over 65,536 characters; leave room for the truncation note.
pub const MAX_COMMENT_CHARS: usize = 60_000;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct GitHubCommentsConfig {
    /// `https://api.github.com`, or `https://<host>/api/v3` for GitHub Enterprise Server.
    pub api_url: String,
    pub http: HttpConfig,
}

impl Default for GitHubCommentsConfig {
    fn default() -> Self {
        Self {
            api_url: "https://api.github.com".into(),
            http: HttpConfig::default(),
        }
    }
}

/// A parsed `owner/name#number`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommentAddress {
    pub owner: String,
    pub name: String,
    pub number: u64,
}

static ADDRESS: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^([A-Za-z0-9](?:[A-Za-z0-9-]{0,38}))/([A-Za-z0-9._-]{1,100})#([1-9][0-9]{0,9})$").expect("valid regex")
});

impl CommentAddress {
    pub fn parse(address: &str) -> Result<Self> {
        let address = address.trim();
        let caps = ADDRESS.captures(address).ok_or_else(|| {
            RoninError::invalid_input(format!(
                "github comment address `{address}`: expected owner/name#number"
            ))
        })?;
        Ok(Self {
            owner: caps[1].to_string(),
            name: caps[2].to_string(),
            number: caps[3].parse().map_err(|_| RoninError::invalid_input("bad number"))?,
        })
    }
}

impl std::fmt::Display for CommentAddress {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}/{}#{}", self.owner, self.name, self.number)
    }
}

pub struct GitHubComments {
    api: HttpClient,
}

#[derive(Debug, Deserialize)]
struct GhComment {
    id: u64,
    #[serde(default)]
    html_url: Option<String>,
}

impl GitHubComments {
    pub fn new(config: GitHubCommentsConfig, token: Secret) -> Result<Self> {
        let api = HttpClient::with_headers(
            "github",
            &config.api_url,
            Auth::Bearer(token),
            config.http,
            &[
                ("accept", "application/vnd.github+json"),
                ("x-github-api-version", "2022-11-28"),
            ],
        )?;
        Ok(Self { api })
    }
}

/// The comment as posted: the subject as a heading, then the body. Deterministic, so what was
/// approved is what is sent.
pub fn comment_body(subject: Option<&str>, body: &str) -> String {
    let text = match subject.map(str::trim).filter(|s| !s.is_empty()) {
        Some(subject) => format!("### {subject}\n\n{body}"),
        None => body.to_string(),
    };
    match text.char_indices().nth(MAX_COMMENT_CHARS) {
        Some((i, _)) => format!(
            "{}\n\n_(truncated by Ronin: the full text is in the run's artifacts)_",
            &text[..i]
        ),
        None => text,
    }
}

#[async_trait]
impl CommChannel for GitHubComments {
    fn kind(&self) -> ChannelKind {
        ChannelKind::PrComment
    }

    fn compose(&self, mut message: OutboundMessage) -> Result<Draft> {
        let address = CommentAddress::parse(&message.address)?;
        message.address = address.to_string();
        message.body = comment_body(message.subject.as_deref(), &message.body);
        // The subject is already the heading; keeping it would post it twice.
        message.subject = None;
        Draft::from_message(ChannelKind::PrComment, message)
    }

    async fn send(&self, draft: &ApprovedDraft) -> Result<SentReceipt> {
        let draft = draft.draft();
        let address = CommentAddress::parse(&draft.target.address)?;
        let path = format!(
            "repos/{}/{}/issues/{}/comments",
            address.owner, address.name, address.number
        );
        let body = comment_body(draft.subject.as_deref(), &draft.body);
        let comment: GhComment = self.api.post(&path, &json!({ "body": body })).await.map_err(|e| {
            if is_status(&e, 404) {
                RoninError::not_found("pull request or issue", address.to_string())
            } else {
                e
            }
        })?;
        let mut receipt = SentReceipt::new(ChannelKind::PrComment, comment.id.to_string());
        receipt.url = comment.html_url;
        Ok(receipt)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_addresses() {
        assert_eq!(
            CommentAddress::parse(" acme/api.rs#17 ").unwrap(),
            CommentAddress {
                owner: "acme".into(),
                name: "api.rs".into(),
                number: 17
            }
        );
        for bad in [
            "acme/api",
            "acme/api#0",
            "acme#17",
            "-acme/api#1",
            "acme/api#17/files",
            "acme/a b#1",
        ] {
            assert!(CommentAddress::parse(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn bodies_carry_the_subject_and_are_clipped() {
        assert_eq!(comment_body(Some("Review"), "- ok"), "### Review\n\n- ok");
        assert_eq!(comment_body(None, "plain"), "plain");
        let long = "x".repeat(MAX_COMMENT_CHARS + 10);
        assert!(comment_body(None, &long).ends_with("artifacts)_"));
    }
}
