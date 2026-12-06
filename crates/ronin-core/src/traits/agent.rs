//! External coding agents (Claude Code and the like) as an engine for the modes that change a
//! repository.
//!
//! An agent edits a worktree on its own, so Ronin cannot check each action as it happens the
//! way it checks its built-in engine's edits. What Ronin still owns: the agent runs with a
//! scrubbed environment (no Ronin credentials), only the tools and commands the task allows, and
//! a turn, cost and time cap; then Ronin runs the project's verification itself, checks the real
//! diff against the mode contract and the escalation rules before committing, and delivers a
//! draft PR. Callers inside a run go through `RunContext::run_agent`, which also enforces the
//! run budget, redacts the prompt and audits the call.

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::Result;
use crate::budget::Usd;
use crate::traits::llm::TokenUsage;
use crate::traits::scm::Worktree;
use crate::traits::workspace::CommandSpec;

/// One unit of work for an agent, in one worktree.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct AgentTask {
    /// What to do: the ticket, the contract, conventions, feedback from the last attempt.
    pub prompt: String,
    /// Rules appended to the agent's own system prompt.
    pub rules: String,
    /// JSON Schema for the final report the agent must return.
    pub report_schema: Value,
    /// Repository commands the agent may run (the project's verification commands).
    pub allowed_commands: Vec<CommandSpec>,
    /// Turn cap for this invocation.
    pub max_turns: u32,
    /// Cost cap for this invocation; `RunContext` lowers it to what the run budget has left.
    pub max_cost: Usd,
    /// A model override for this invocation (agent-specific names or aliases).
    pub model: Option<String>,
}

/// How an invocation ended.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct AgentOutcome {
    /// The agent finished its turn normally.
    pub ok: bool,
    /// The agent's own end state (`success`, `error_max_turns`, `error_max_budget_usd`, …).
    pub end: String,
    /// Its final message.
    pub result: String,
    /// The final report, when it returned one matching `report_schema`.
    pub report: Option<Value>,
    pub usage: TokenUsage,
    pub cost: Usd,
    pub turns: u32,
    pub model: String,
    /// Tool calls the agent's permission rules refused, as `tool: input` lines.
    pub denied: Vec<String>,
}

#[async_trait]
pub trait CodingAgent: Send + Sync {
    /// The name config and routing use, e.g. `claude_code`.
    fn name(&self) -> &str;

    /// Runs the task in the worktree and returns when the agent is done or a cap stops it.
    async fn run(&self, worktree: &Worktree, task: &AgentTask) -> Result<AgentOutcome>;

    /// Whether the agent is installed and usable; returns its version.
    async fn health(&self) -> Result<String>;

    /// Repository instruction files the agent reads by itself (Claude Code: `CLAUDE.md`), so
    /// Ronin does not repeat them in the task.
    fn reads_on_its_own(&self) -> Vec<String> {
        Vec::new()
    }
}
