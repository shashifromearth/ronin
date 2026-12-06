use std::collections::BTreeMap;
use std::fmt;

use async_trait::async_trait;
use serde::{Deserialize, Serialize};

use crate::Result;
use crate::traits::scm::Worktree;
use crate::workspace::RelPath;

/// One process, run directly (never through a shell) in the worktree.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CommandSpec {
    pub program: String,
    #[serde(default)]
    pub args: Vec<String>,
    #[serde(default = "default_timeout")]
    pub timeout_secs: u64,
    /// Extra environment on top of the scrubbed base (see [`crate::workspace::PASSTHROUGH_ENV`]).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub env: BTreeMap<String, String>,
}

fn default_timeout() -> u64 {
    600
}

impl CommandSpec {
    pub fn new<I, S>(program: impl Into<String>, args: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        Self {
            program: program.into(),
            args: args.into_iter().map(Into::into).collect(),
            timeout_secs: default_timeout(),
            env: BTreeMap::new(),
        }
    }

    /// `"cargo test --quiet"` → program + args, split on whitespace (no quoting, no shell).
    pub fn parse(line: &str) -> Option<Self> {
        let mut parts = line.split_whitespace();
        let program = parts.next()?;
        Some(Self::new(program, parts))
    }

    #[must_use]
    pub fn with_timeout(mut self, secs: u64) -> Self {
        self.timeout_secs = secs;
        self
    }

    #[must_use]
    pub fn with_env(mut self, key: impl Into<String>, value: impl Into<String>) -> Self {
        self.env.insert(key.into(), value.into());
        self
    }
}

impl fmt::Display for CommandSpec {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.program)?;
        for arg in &self.args {
            write!(f, " {arg}")?;
        }
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CommandOutput {
    /// `None` when killed (timeout) or terminated by a signal.
    pub exit_code: Option<i32>,
    pub timed_out: bool,
    pub duration_ms: u64,
    /// The tail of each stream, where test failures and compiler errors end up.
    pub stdout: String,
    pub stderr: String,
}

impl CommandOutput {
    pub fn success(&self) -> bool {
        !self.timed_out && self.exit_code == Some(0)
    }

    /// The last non-empty lines of stderr then stdout: a summary line for reports.
    pub fn summary(&self, lines: usize) -> String {
        let pick = |text: &str| -> Vec<String> {
            text.lines()
                .map(str::trim_end)
                .filter(|l| !l.trim().is_empty())
                .map(str::to_string)
                .collect()
        };
        let mut all = pick(&self.stderr);
        all.extend(pick(&self.stdout));
        let start = all.len().saturating_sub(lines);
        let tail = all[start..].join("\n");
        if self.timed_out {
            format!("timed out after {} ms\n{tail}", self.duration_ms)
        } else {
            tail
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SearchHit {
    pub path: String,
    /// 1-based.
    pub line: u32,
    pub text: String,
}

/// File and process access inside a worktree. Implementations must keep every operation inside
/// `worktree.path` (no symlink escapes) and must never run a shell. Policy (who may write what,
/// which commands are allowed, read-before-write) is applied by `RunContext`, not here.
#[async_trait]
pub trait Workspace: Send + Sync {
    /// `None` if the file does not exist.
    async fn read(&self, worktree: &Worktree, path: &RelPath) -> Result<Option<String>>;

    /// Creates parent directories as needed.
    async fn write(&self, worktree: &Worktree, path: &RelPath, content: &str) -> Result<()>;

    /// Repo-relative paths with `/` separators, sorted, skipping VCS and build output.
    async fn list(&self, worktree: &Worktree, limit: usize) -> Result<Vec<String>>;

    /// Case-insensitive literal search in text files.
    async fn search(&self, worktree: &Worktree, needle: &str, limit: usize) -> Result<Vec<SearchHit>>;

    async fn exec(&self, worktree: &Worktree, command: &CommandSpec) -> Result<CommandOutput>;
}
