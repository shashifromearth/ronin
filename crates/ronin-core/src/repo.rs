//! Repositories and the scheduler lane key derived from them.

use std::fmt;
use std::path::PathBuf;
use std::str::FromStr;

use serde::{Deserialize, Serialize};

use crate::RoninError;

str_enum! {
    /// Where a repository is hosted.
    pub enum ScmKind {
        LocalGit => "local_git",
        GitHub => "github",
        GitLab => "gitlab",
        AzureRepos => "azure_repos",
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct RepoRef {
    pub provider: ScmKind,
    /// Org, user or group. For Azure Repos: `org/project`.
    pub owner: String,
    pub name: String,
    #[serde(default = "default_branch")]
    pub default_branch: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub clone_url: Option<String>,
    /// An existing checkout to create worktrees from. Cloned into the workspace when absent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub local_path: Option<PathBuf>,
}

fn default_branch() -> String {
    "main".to_string()
}

impl RepoRef {
    pub fn new(provider: ScmKind, owner: impl Into<String>, name: impl Into<String>) -> Self {
        Self {
            provider,
            owner: owner.into(),
            name: name.into(),
            default_branch: default_branch(),
            clone_url: None,
            local_path: None,
        }
    }

    #[must_use]
    pub fn with_default_branch(mut self, branch: impl Into<String>) -> Self {
        self.default_branch = branch.into();
        self
    }

    #[must_use]
    pub fn with_local_path(mut self, path: impl Into<PathBuf>) -> Self {
        self.local_path = Some(path.into());
        self
    }

    /// `owner/name`, as hosts display it.
    pub fn slug(&self) -> String {
        format!("{}/{}", self.owner, self.name)
    }

    /// Case-insensitive identity used for scheduling and memory filters.
    pub fn key(&self) -> RepoKey {
        RepoKey(format!(
            "{}:{}/{}",
            self.provider,
            self.owner.to_ascii_lowercase(),
            self.name.to_ascii_lowercase()
        ))
    }
}

impl fmt::Display for RepoRef {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}:{}/{}", self.provider, self.owner, self.name)
    }
}

/// Parses `github:acme/api`, `acme/api` (GitHub), `azure_repos:org/project/repo` and
/// `local_git:/path/to/checkout`.
impl FromStr for RepoRef {
    type Err = RoninError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let s = s.trim();
        let (provider, rest) = match s.split_once(':') {
            Some((prefix, rest)) => match prefix.parse::<ScmKind>() {
                Ok(kind) => (kind, rest),
                Err(_) => (ScmKind::GitHub, s),
            },
            None => (ScmKind::GitHub, s),
        };
        let invalid = || RoninError::invalid_input(format!("invalid repository `{s}`"));

        if provider == ScmKind::LocalGit {
            let path = PathBuf::from(rest);
            let name = path
                .file_name()
                .and_then(|n| n.to_str())
                .filter(|n| !n.is_empty())
                .ok_or_else(invalid)?
                .to_string();
            return Ok(RepoRef::new(ScmKind::LocalGit, "local", name).with_local_path(path));
        }

        let (owner, name) = rest
            .trim_matches('/')
            .rsplit_once('/')
            .filter(|(owner, name)| !owner.is_empty() && !name.is_empty())
            .ok_or_else(invalid)?;
        Ok(RepoRef::new(provider, owner, name.trim_end_matches(".git")))
    }
}

/// Normalised repository identity: `github:acme/api`.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(transparent)]
pub struct RepoKey(String);

impl RepoKey {
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for RepoKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_common_forms() {
        let r: RepoRef = "github:Acme/API".parse().unwrap();
        assert_eq!((r.provider, r.slug().as_str()), (ScmKind::GitHub, "Acme/API"));
        assert_eq!(r.key().as_str(), "github:acme/api");

        let r: RepoRef = "acme/api.git".parse().unwrap();
        assert_eq!((r.provider, r.name.as_str()), (ScmKind::GitHub, "api"));

        let r: RepoRef = "azure_repos:contoso/platform/billing".parse().unwrap();
        assert_eq!((r.owner.as_str(), r.name.as_str()), ("contoso/platform", "billing"));

        let r: RepoRef = "local_git:/src/ronin".parse().unwrap();
        assert_eq!(r.name, "ronin");
        assert!(r.local_path.is_some());

        assert!("nope".parse::<RepoRef>().is_err());
    }
}
