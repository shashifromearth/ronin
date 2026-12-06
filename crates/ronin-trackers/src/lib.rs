//! Issue trackers, normalised into `ronin_core::task::Task`.
//!
//! Every tracker implements the read-only `IssueTracker` trait. Writing to a tracker (a Jira
//! comment) is a `CommChannel` draft and goes through the send gate like any other message.
//!
//! Shipped, all on the same [`http`] client:
//!
//! * [`JiraTracker`]: Jira Cloud and Data Center (JQL, ADF or wiki markup descriptions).
//! * [`AzureDevOpsTracker`]: Azure DevOps Services and Server (WIQL, HTML descriptions).
//! * [`GitHubIssuesTracker`]: GitHub Issues on github.com and Enterprise Server.
//! * [`LinearTracker`]: Linear (GraphQL).
//!
//! Configs are safe to log and to keep in `config.toml`; each constructor takes its credential
//! separately as a `Secret`.

pub mod adf;
pub mod azure_devops;
pub mod github;
pub mod html;
pub mod jira;
mod labels;
pub mod linear;
mod repos;

/// The shared client, re-exported so `ronin_trackers::http` keeps working.
pub use ronin_http as http;

pub use azure_devops::{AzureAuth, AzureCliToken, AzureDevOpsConfig, AzureDevOpsTracker};
pub use github::{GitHubIssuesConfig, GitHubIssuesTracker, GitHubTriggers, GitHubTriggersConfig};
pub use http::{Auth, HttpClient, HttpConfig};
pub use jira::{JiraConfig, JiraDeployment, JiraTracker, RepoMapping};
pub use linear::{LinearAuth, LinearConfig, LinearTracker};
