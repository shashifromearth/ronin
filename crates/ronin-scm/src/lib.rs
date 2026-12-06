//! Source control for Ronin.
//!
//! * [`LocalGit`]: per-task worktrees, diffs, conventional commits and non-force pushes with the
//!   user's own `git`. On its own it serves repositories with no PR host.
//! * [`GitHubScm`]: `LocalGit` for the worktree half plus the GitHub REST/GraphQL API for draft
//!   pull requests. GitLab and Azure Repos compose `LocalGit` the same way.

pub mod git;
pub mod github;
pub mod local;

pub use github::{GitHubConfig, GitHubScm};
pub use local::{LocalGit, LocalGitConfig};
