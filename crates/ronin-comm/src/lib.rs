//! Communication channels behind `ronin_core::traits::comm::CommChannel`.
//!
//! Every channel only *composes* drafts. Delivery happens when the core send gate releases a
//! draft (a human approval, or `send_policy` allowing the target) and `Services::send_draft`
//! hands the channel an `ApprovedDraft`, the only thing `send` accepts.
//!
//! Shipped: [`SlackComm`], [`GitHubComments`] (pull request and issue comments) and
//! [`JiraComments`]. Teams and Email implement the same trait.

pub mod github;
pub mod jira;
pub mod slack;

pub use github::{CommentAddress, GitHubComments, GitHubCommentsConfig};
pub use jira::{JiraComments, JiraCommentsConfig};
pub use slack::{SlackAddress, SlackComm, SlackConfig};
