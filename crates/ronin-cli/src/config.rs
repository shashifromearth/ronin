//! `config.toml`: everything about a Ronin install except secrets (those live in the keyring or
//! `RONIN_*` variables, see `secrets.rs`). Relative paths are relative to the config file.

use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};

use ronin_agents::{AiderConfig, ClaudeCodeConfig, CodexConfig, CopilotConfig, GeminiConfig};
use ronin_comm::SlackConfig;
use ronin_core::budget::Budget;
use ronin_core::budget::Usd;
use ronin_core::circuit::CircuitBreakerConfig;
use ronin_core::mode::ModeKind;
use ronin_core::policy::SendPolicyConfig;
use ronin_core::task::TrackerKind;
use ronin_core::{Result, RoninError};
use ronin_llm::{AnthropicConfig, OpenAiConfig};
use ronin_memory::{Bm25Params, HybridConfig};
use ronin_modes::{AnalysisConfig, DevelopmentConfig, ReviewConfig, TriageConfig};
use ronin_scheduler::{SchedulerConfig, TriggerConfig};
use ronin_scm::{GitHubConfig, LocalGitConfig};
use ronin_trackers::{AzureDevOpsConfig, GitHubIssuesConfig, GitHubTriggersConfig, JiraConfig, LinearConfig};
use serde::Deserialize;

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Config {
    pub ronin: General,
    pub llm: LlmSection,
    pub memory: MemorySection,
    pub store: StoreSection,
    pub trackers: TrackersSection,
    pub scm: ScmSection,
    pub comm: CommSection,
    pub send: SendPolicyConfig,
    pub scheduler: SchedulerConfig,
    pub budget: Budget,
    pub breakers: CircuitBreakerConfig,
    pub modes: ModesSection,
    pub agents: AgentsSection,
    pub api: ApiSection,
    pub mcp: McpSection,
    pub triggers: TriggersSection,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct General {
    /// State, memory, worktrees. Relative to the config file.
    pub data_dir: PathBuf,
    /// The human this install acts for when approving: recorded in the audit log. Defaults to
    /// the OS user name.
    pub actor: Option<String>,
    /// Use the OS keyring for secrets (falls back to env when the platform has none).
    pub keyring: bool,
    /// Take `github_token`, when it is not set elsewhere, from the GitHub CLI's sign-in
    /// (`gh auth token`). Nothing is copied: Ronin asks `gh` each time it starts.
    pub github_cli_login: bool,
}

impl Default for General {
    fn default() -> Self {
        Self {
            data_dir: PathBuf::from(".ronin"),
            actor: None,
            keyring: true,
            github_cli_login: false,
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LlmBackend {
    #[default]
    Openai,
    Anthropic,
}

impl LlmBackend {
    pub fn as_str(self) -> &'static str {
        match self {
            LlmBackend::Openai => "openai",
            LlmBackend::Anthropic => "anthropic",
        }
    }
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct LlmSection {
    /// The default model provider. Unset: the only one configured, else `openai`.
    pub provider: Option<LlmBackend>,
    /// Who embeds memories for semantic recall. Unset: `openai` when configured. Claude has no
    /// embeddings API, so a Claude-only install recalls memories by keyword.
    pub embeddings: Option<LlmBackend>,
    /// Also serves OpenAI-compatible servers (vLLM, LM Studio, Ollama's `/v1`) via `base_url`.
    pub openai: Option<OpenAiConfig>,
    /// Claude, through the Anthropic Messages API.
    pub anthropic: Option<AnthropicConfig>,
    /// A model per mode, as `model` (default provider) or `provider:model`, e.g.
    /// `triage = "anthropic:claude-haiku-5-5"`.
    pub modes: BTreeMap<String, String>,
}

impl LlmSection {
    /// The default provider: explicit, else the only one configured, else OpenAI.
    pub fn default_provider(&self) -> LlmBackend {
        match (self.provider, &self.openai, &self.anthropic) {
            (Some(p), _, _) => p,
            (None, None, Some(_)) => LlmBackend::Anthropic,
            _ => LlmBackend::Openai,
        }
    }

    /// The memory embedder: explicit, else OpenAI when configured.
    pub fn embedder(&self) -> Option<LlmBackend> {
        self.embeddings.or(self.openai.as_ref().map(|_| LlmBackend::Openai))
    }
}

/// External coding agents that can make the change in Development, BugFix, Tester and Docs
/// (`[modes.development] engine`).
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct AgentsSection {
    pub claude_code: Option<ClaudeCodeConfig>,
    pub codex: Option<CodexConfig>,
    pub gemini: Option<GeminiConfig>,
    pub copilot: Option<CopilotConfig>,
    pub aider: Option<AiderConfig>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MemoryBackend {
    /// A JSON index file in `data_dir`: one machine, no services.
    #[default]
    Local,
    Qdrant,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct MemorySection {
    pub backend: MemoryBackend,
    /// Local index file; default `<data_dir>/memory.json`.
    pub path: Option<PathBuf>,
    pub qdrant: QdrantSection,
    pub hybrid: HybridConfig,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct QdrantSection {
    /// gRPC endpoint, usually port 6334.
    pub url: String,
    pub collection: String,
    pub timeout_secs: u64,
    pub bm25: Bm25Params,
}

impl Default for QdrantSection {
    fn default() -> Self {
        Self {
            url: "http://localhost:6334".into(),
            collection: "ronin_memory".into(),
            timeout_secs: 10,
            bm25: Bm25Params::default(),
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StoreBackend {
    /// A JSON snapshot in `data_dir`, safe for several local processes.
    #[default]
    Local,
    Mongo,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct StoreSection {
    pub backend: StoreBackend,
    /// Local state file; default `<data_dir>/state.json`.
    pub path: Option<PathBuf>,
    pub mongo: MongoSection,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct MongoSection {
    /// The URI is a secret (`mongo_uri`): it usually carries credentials.
    pub database: String,
}

impl Default for MongoSection {
    fn default() -> Self {
        Self {
            database: "ronin".into(),
        }
    }
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct TrackersSection {
    /// For `ronin run KEY` and `tasks pull` without `--tracker`.
    pub default: Option<TrackerKind>,
    pub jira: Option<JiraConfig>,
    pub azure_devops: Option<AzureDevOpsConfig>,
    /// GitHub Issues; shares the `github_token` secret with `[scm.github]`.
    pub github: Option<GitHubIssuesConfig>,
    pub linear: Option<LinearConfig>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ScmSection {
    /// Worktrees, commits and pushes. Always on.
    pub local: LocalGitConfig,
    pub github: Option<GitHubConfig>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct CommSection {
    pub slack: Option<SlackConfig>,
    /// Comment drafts on Jira issues (Triage, replies), from `[trackers.jira]` and `jira_token`.
    pub jira_comments: bool,
    /// Comment drafts on GitHub PRs and issues (Review, Triage), from `[scm.github]` or
    /// `[trackers.github]` and `github_token`.
    pub github_comments: bool,
}

impl Default for CommSection {
    fn default() -> Self {
        Self {
            slack: None,
            jira_comments: true,
            github_comments: true,
        }
    }
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ModesSection {
    /// Also used by BugFix, Tester and Docs, which run the same loop under their own contracts.
    pub development: DevelopmentConfig,
    pub analysis: AnalysisConfig,
    pub review: ReviewConfig,
    pub triage: TriageConfig,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ApiSection {
    pub bind: SocketAddr,
}

impl Default for ApiSection {
    fn default() -> Self {
        Self {
            bind: SocketAddr::from(([127, 0, 0, 1], 7878)),
        }
    }
}

/// `ronin mcp`: Ronin as tools for the developer's own AI assistant.
#[derive(Debug, Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct McpSection {
    /// Offer only the tools that change nothing (as `ronin mcp --read-only`).
    pub read_only: bool,
    /// Cost cap for a run started from an assistant, below `[budget] max_cost`.
    pub max_cost_usd: Option<f64>,
    /// The longest `start_run` waits for a result before returning.
    pub max_wait_secs: u64,
}

impl Default for McpSection {
    fn default() -> Self {
        Self {
            read_only: false,
            max_cost_usd: None,
            max_wait_secs: 600,
        }
    }
}

/// Labels and comments on the code host that queue runs. Off until `[triggers.github]` is set.
#[derive(Debug, Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct TriggersSection {
    /// How often `ronin serve` polls; 0: only `ronin triggers poll`.
    pub poll_secs: u64,
    /// Comment prefix: `/ronin fix`.
    pub command: String,
    /// Words after the prefix and the mode each starts. Set: replaces the defaults.
    pub commands: BTreeMap<String, ModeKind>,
    /// Labels and the mode each starts. Set: replaces the defaults.
    pub labels: BTreeMap<String, ModeKind>,
    /// Who may trigger runs; `me` is the token's owner.
    pub allowed_users: Vec<String>,
    /// Also anyone the code host says has access to the repository.
    pub allow_collaborators: bool,
    /// Triggered runs per rolling hour; 0: no limit.
    pub max_runs_per_hour: u32,
    /// Cost cap for a triggered run, below `[budget] max_cost`.
    pub max_cost_usd: Option<f64>,
    /// How far back the first poll after a start looks, in minutes (at most a week).
    pub lookback_mins: u64,
    pub github: Option<GitHubTriggersConfig>,
}

impl Default for TriggersSection {
    fn default() -> Self {
        let d = TriggerConfig::default();
        Self {
            poll_secs: d.poll_secs,
            command: d.command,
            commands: d.commands,
            labels: d.labels,
            allowed_users: d.allowed_users,
            allow_collaborators: d.allow_collaborators,
            max_runs_per_hour: d.max_runs_per_hour,
            max_cost_usd: None,
            lookback_mins: d.lookback_mins,
            github: None,
        }
    }
}

impl TriggersSection {
    /// The scheduler's view, with `[budget]` for triggered runs.
    pub fn to_config(&self, budget: &Budget) -> Result<TriggerConfig> {
        let max_cost = self
            .max_cost_usd
            .map(|usd| {
                if usd.is_finite() && usd > 0.0 {
                    Ok(Usd::from_dollars(usd))
                } else {
                    Err(RoninError::Config(
                        "[triggers] max_cost_usd must be a positive number".into(),
                    ))
                }
            })
            .transpose()?;
        if self.command.trim().is_empty() && self.labels.is_empty() {
            return Err(RoninError::Config(
                "[triggers] has neither a command nor labels: nothing could trigger a run".into(),
            ));
        }
        if self.allowed_users.iter().all(|u| u.trim().is_empty()) && !self.allow_collaborators {
            return Err(RoninError::Config(
                "[triggers] allowed_users is empty and allow_collaborators is off: nobody could trigger a run".into(),
            ));
        }
        Ok(TriggerConfig {
            poll_secs: self.poll_secs,
            command: self.command.trim().to_string(),
            commands: self.commands.clone(),
            labels: self.labels.clone(),
            allowed_users: self.allowed_users.clone(),
            allow_collaborators: self.allow_collaborators,
            max_runs_per_hour: self.max_runs_per_hour,
            budget: budget.clone(),
            max_cost,
            lookback_mins: self.lookback_mins,
        })
    }
}

/// A loaded config and where it came from.
#[derive(Debug, Clone)]
pub struct Loaded {
    pub config: Config,
    /// `None`: no file found, defaults in use.
    pub path: Option<PathBuf>,
    /// Relative paths resolve against this.
    pub root: PathBuf,
}

impl Loaded {
    pub fn resolve(&self, path: &Path) -> PathBuf {
        if path.is_absolute() {
            path.to_path_buf()
        } else {
            self.root.join(path)
        }
    }

    pub fn data_dir(&self) -> PathBuf {
        self.resolve(&self.config.ronin.data_dir)
    }

    pub fn store_path(&self) -> PathBuf {
        self.config
            .store
            .path
            .as_deref()
            .map_or_else(|| self.data_dir().join("state.json"), |p| self.resolve(p))
    }

    pub fn memory_path(&self) -> PathBuf {
        self.config
            .memory
            .path
            .as_deref()
            .map_or_else(|| self.data_dir().join("memory.json"), |p| self.resolve(p))
    }

    pub fn dotenv_path(&self) -> PathBuf {
        self.root.join(".env")
    }

    /// `[trackers] default`, else the first configured tracker (Jira, Azure DevOps, GitHub,
    /// Linear), else Jira.
    pub fn default_tracker(&self) -> TrackerKind {
        let t = &self.config.trackers;
        t.default
            .or_else(|| t.jira.as_ref().map(|_| TrackerKind::Jira))
            .or_else(|| t.azure_devops.as_ref().map(|_| TrackerKind::AzureDevOps))
            .or_else(|| t.github.as_ref().map(|_| TrackerKind::GitHub))
            .or_else(|| t.linear.as_ref().map(|_| TrackerKind::Linear))
            .unwrap_or(TrackerKind::Jira)
    }
}

pub const DEFAULT_FILE: &str = "config.toml";

/// `--config`, else `RONIN_CONFIG`, else `./config.toml` if present, else the per-user config
/// `ronin setup` writes (see `setup::user_config_file`) if present, else defaults.
pub fn load(explicit: Option<&Path>) -> Result<Loaded> {
    let cwd = std::env::current_dir()?;
    let candidate = match explicit {
        Some(path) => Some(path.to_path_buf()),
        None => Some(cwd.join(DEFAULT_FILE))
            .filter(|p| p.is_file())
            .or_else(|| crate::setup::user_config_file(|k| std::env::var(k).ok()).filter(|p| p.is_file())),
    };
    let Some(path) = candidate else {
        return Ok(Loaded {
            config: Config::default(),
            path: None,
            root: cwd,
        });
    };
    let text = std::fs::read_to_string(&path)
        .map_err(|e| RoninError::Config(format!("cannot read `{}`: {e}", path.display())))?;
    let config = parse(&text).map_err(|e| RoninError::Config(format!("`{}`: {e}", path.display())))?;
    let path = std::path::absolute(&path)?;
    let root = path.parent().map_or_else(|| cwd.clone(), Path::to_path_buf);
    Ok(Loaded {
        config,
        path: Some(path),
        root,
    })
}

pub fn parse(text: &str) -> std::result::Result<Config, String> {
    toml::from_str(text).map_err(|e| e.to_string())
}

/// What `ronin init` writes: every section, commented, safe defaults.
pub const TEMPLATE: &str = r#"# Ronin configuration. Secrets never go here: store them with `ronin secrets set <name>`
# (OS keyring) or as RONIN_<NAME> environment variables / a .env file next to this one.
# Relative paths are relative to this file.

[ronin]
data_dir = ".ronin"          # local state, memory and worktrees
# actor = "alice"            # your name on approvals (default: OS user)
# github_cli_login = true    # github_token from your GitHub CLI sign-in (gh auth token) if not set

[send]
# draft_only (default): nothing leaves without a human approval.
# allow_list: auto-send only to the targets below. autonomous: send everything (not advised).
mode = "draft_only"
allow_list = []              # e.g. ["slack:#ronin-status"]

[llm]
# provider = "anthropic"     # the default model; unset: the only one configured, else openai
# embeddings = "openai"      # who embeds memories; Claude has none (keyword recall only)

[llm.openai]                 # secret: openai_api_key
model = "gpt-4.1"
# base_url = "https://api.openai.com/v1"   # any OpenAI-compatible server works
# embedding_model = "text-embedding-3-small"
# embedding_dimensions = 1536
# [llm.openai.http]          # how long one answer may take, and retries on errors
# timeout_secs = 300         # a server on this computer (localhost) defaults to 1800
# max_retries = 3            # … and to 0: a retry makes a local model start the prompt again
[llm.openai.pricing."gpt-4.1"]
input_per_mtok = 2.0
output_per_mtok = 8.0
[llm.openai.pricing."text-embedding-3-small"]
input_per_mtok = 0.02
output_per_mtok = 0.0

# [llm.anthropic]            # Claude; secret: anthropic_api_key
# model = "claude-opus-5-5"
# effort = "high"            # low | medium | high | xhigh | max
# refusal_fallback = true    # a refused request is retried on a fallback model in the same call
# [llm.anthropic.pricing."claude-opus-5-5"]     # USD per million tokens; check current prices
# input_per_mtok = 4.0
# output_per_mtok = 20.0
# [llm.anthropic.pricing."claude-sonnet-5-5"]
# input_per_mtok = 2.0
# output_per_mtok = 10.0
# [llm.anthropic.pricing."claude-haiku-5-5"]
# input_per_mtok = 0.10
# output_per_mtok = 0.50

# [llm.modes]                # a model per mode: "model" or "provider:model"
# triage = "anthropic:claude-haiku-5-5"
# review = "anthropic:claude-opus-5-5"

[memory]
backend = "local"            # or "qdrant" (see docker-compose.yml)
# [memory.qdrant]
# url = "http://localhost:6334"

[store]
backend = "local"            # or "mongo" (secret: mongo_uri)
# [store.mongo]
# database = "ronin"

[trackers]
default = "jira"

# [trackers.jira]            # secret: jira_token
# base_url = "https://acme.atlassian.net"
# email = "you@acme.com"
# default_project = "PROJ"
# [trackers.jira.repos]
# label_prefix = "repo:"
# projects = { PROJ = "github:acme/api" }

# [trackers.azure_devops]    # secret: azure_devops_pat, unless auth = "azure_cli"
# org_url = "https://dev.azure.com/acme"
# project = "Platform"
# auth = "azure_cli"         # your `az login` (SSO) instead of a personal access token
# [trackers.azure_devops.repos]
# projects = { Platform = "github:acme/api" }

# [trackers.github]          # GitHub Issues; secret: github_token
# repos = ["acme/api"]

# [trackers.linear]          # secret: linear_api_key
# team = "ENG"
# [trackers.linear.repos]
# projects = { ENG = "github:acme/api" }

[scm.local]
workspace = ".ronin/workspace"
branch_prefix = "ronin/"
# identity = { name = "Ronin", email = "ronin@localhost" }   # commit author

# [scm.github]               # secret: github_token
# api_url = "https://api.github.com"

# [comm.slack]               # secret: slack_bot_token

[comm]
# Comment drafts on tickets and PRs, built from the tracker/SCM sections above. Drafts only:
# they post when a human approves them, like every other message.
jira_comments = true
github_comments = true

[budget]                     # per run
max_cost = 5.0
max_llm_calls = 150
max_tokens = 400000
max_steps = 60
max_wall_clock_secs = 3600

[scheduler]
max_concurrent_lanes = 4
max_attempts = 3
pr_sync_secs = 300           # how often `ronin serve` checks the PRs Ronin opened (ready, checks,
                             # review, merged, closed) for the task timelines; 0 = off

[modes.development]
max_fix_attempts = 2
# engine = "claude_code"     # who makes the change: "builtin" (default) or a coding agent below
#                            # ("claude_code", "codex", "gemini", "copilot", "aider").
#                            # Ronin still verifies, checks the diff, commits and opens the draft PR.
# Detected from the repo (Cargo, npm, Go, Python…) when unset. Run directly, never via a shell.
# [modes.development.commands]
# check = [{ program = "cargo", args = ["check"] }]
# test  = [{ program = "cargo", args = ["test"] }]                          # unit tests
# integration = [{ program = "cargo", args = ["test", "--test", "api"] }]   # never detected
# smoke = [{ program = "make", args = ["smoke"] }]                         # never detected
# lint  = [{ program = "cargo", args = ["clippy", "--", "-D", "warnings"] }]
# coverage = [{ program = "cargo", args = ["llvm-cov", "--summary-only"] }]   # Tester only
# Full verification runs check, test, integration, smoke, then lint; reports and timelines name
# each stage and read test counts from common runners (cargo, pytest, Jest, Go, Maven, dotnet).
# BugFix, Tester and Docs use these settings too.

# [modes.analysis]
# churn_days = 90            # history window for hotspots

# [modes.review]
# max_comments = 25

# [[modes.triage.routes]]     # teams Triage may propose; none: it suggests an area in words
# name = "Identity"
# owns = "login, sessions, SSO"

# [agents.claude_code]       # Claude Code as the engine, run headless in the task worktree
# command = "claude"         # or a full path
# auth = "login"             # your Claude login on this machine; "api_key" uses anthropic_api_key
# model = "opus"             # unset: Claude Code's default
# max_turns = 60
# max_cost_usd = 5.0         # per invocation; also capped by [budget]
# timeout_secs = 1800
# sandbox = "auto"           # shell sandbox where supported (macOS, Linux, WSL2); "on" | "off"
# allowed_tools = []         # extra permission rules, e.g. ["Bash(npm run build *)"]

# [agents.codex]             # OpenAI Codex CLI (`codex exec`), sandboxed to the worktree, no network
# command = "codex"
# auth = "login"             # your `codex login`; "api_key" passes openai_api_key as CODEX_API_KEY
# model = "gpt-5-codex"      # unset: the CLI's default
# timeout_secs = 1800
# pricing = { input_per_mtok = 1.25, output_per_mtok = 10.0 }   # Codex reports tokens, not cost
# config = []                # extra `-c key=value`; nothing that loosens the sandbox is accepted

# [agents.gemini]            # Gemini CLI (`gemini -p`), tools limited by a deny-by-default policy
# command = "gemini"
# auth = "login"             # your Gemini CLI login; "api_key" uses gemini_api_key
# model = "pro"
# max_turns = 60
# timeout_secs = 1800
# sandbox = "docker"         # run its tools in the CLI's sandbox; unset: off
# allowed_commands = []      # commands it may run besides the verify commands, e.g. ["npm run build"]
# trust_workspace = false    # true: apply the repo's own .gemini/settings.json
# pricing = { input_per_mtok = 1.25, output_per_mtok = 10.0 }

# [agents.copilot]           # GitHub Copilot CLI (`copilot -p`): file tools and the listed commands only
# command = "copilot"
# auth = "login"             # your `copilot login`; "api_key" passes copilot_github_token (fine-grained,
#                            # "Copilot Requests" only)
# model = "auto"             # or a model your Copilot plan offers; unset: the CLI's default
# timeout_secs = 1800
# allowed_commands = []      # commands it may run besides the verify commands, e.g. ["npm run build"]
# pricing = { input_per_mtok = 1.25, output_per_mtok = 10.0 }   # charged from reported tokens, if any

# [agents.aider]             # Aider (`aider --message-file`): no auto-commits, no shell commands
# command = "aider"
# model = "sonnet"
# keys = ["anthropic"]       # Ronin secrets passed to it: "anthropic", "openai"
# edit_format = "diff"
# timeout_secs = 1800
# trust_repo_config = false  # true: let it read the repo's .env and .aider.* files (they can
#                            # point it at another API endpoint, with your key)

[api]
bind = "127.0.0.1:7878"      # changes need the api_token secret

[mcp]                        # `ronin mcp`: Ronin as tools for your AI assistant (Claude Code, Cursor…)
read_only = false            # true: only the tools that change nothing (or `ronin mcp --read-only`)
# max_cost_usd = 2.0         # cost cap for runs an assistant starts, below [budget] max_cost
max_wait_secs = 600          # the longest start_run waits for a result before returning

# Triggers: label a GitHub issue `ronin:fix` or comment `/ronin fix` on it, and `ronin serve`
# queues the run. Polled, so no public URL or webhook. Needs [trackers.github] and github_token.
# [triggers]
# poll_secs = 60             # how often `ronin serve` looks; 0: only `ronin triggers poll`
# allowed_users = ["me"]     # who may trigger runs; "me" is the github_token's owner
# allow_collaborators = false  # true: also people GitHub marks owner/member/collaborator
# max_runs_per_hour = 4      # across all triggers; 0: no limit
# max_cost_usd = 2.0         # cost cap per triggered run, below [budget] max_cost
# command = "/ronin"         # `/ronin fix`, `/ronin triage`, `/ronin review` (on a PR)…
# [triggers.labels]          # setting this replaces the default labels
# "ronin:fix" = "development"
# "ronin:triage" = "triage"
# "ronin:review" = "review"
# [triggers.github]
# repos = ["you/project"]    # default: [trackers.github] repos

# Tracing: set OTEL_EXPORTER_OTLP_ENDPOINT (or pass --otlp-endpoint) to export every run as an
# OpenTelemetry trace over OTLP/HTTP, e.g. http://localhost:4318. Headers: OTEL_EXPORTER_OTLP_HEADERS.
"#;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_template_parses_and_is_safe() {
        let config = parse(TEMPLATE).unwrap();
        assert_eq!(config.send.mode, ronin_core::policy::SendPolicy::DraftOnly);
        assert_eq!(config.llm.openai.as_ref().unwrap().model, "gpt-4.1");
        assert_eq!(config.memory.backend, MemoryBackend::Local);
        assert!(config.api.bind.ip().is_loopback());
        assert!(config.trackers.jira.is_none());
        assert!(config.comm.jira_comments && config.comm.github_comments);
        assert!(!config.mcp.read_only && config.mcp.max_cost_usd.is_none());
        assert!(config.triggers.github.is_none(), "triggers are off until configured");
        assert_eq!(config.triggers.allowed_users, vec!["me".to_string()]);
    }

    /// The commented `[triggers]` example parses as written once uncommented, and is safe.
    #[test]
    fn the_templates_trigger_example_parses() {
        let mut text = String::new();
        let mut on = false;
        for line in TEMPLATE.lines() {
            let bare = line.strip_prefix("# ").unwrap_or(line);
            if bare.starts_with('[') {
                on = bare.starts_with("[triggers");
            }
            if line.trim().is_empty() {
                on = false;
            }
            if on && line.starts_with("# ") {
                text.push_str(bare);
                text.push('\n');
            }
        }
        let config = parse(&text).unwrap_or_else(|e| panic!("{e}\n{text}"));
        let t = &config.triggers;
        assert_eq!(t.github.as_ref().unwrap().repos, vec!["you/project".to_string()]);
        assert_eq!(t.labels["ronin:fix"], ModeKind::Development);
        assert_eq!(t.commands["review"], ModeKind::Review, "default commands kept");
        let built = t.to_config(&config.budget).unwrap();
        assert_eq!(built.max_cost, Some(Usd::from_dollars(2.0)));
        assert!(!built.allow_collaborators);
        assert!(
            parse("[triggers]\nmax_cost_usd = -1\n")
                .unwrap()
                .triggers
                .to_config(&config.budget)
                .is_err()
        );
        assert!(
            parse("[triggers]\nallowed_users = []\n")
                .unwrap()
                .triggers
                .to_config(&config.budget)
                .is_err(),
            "nobody allowed"
        );
        assert!(
            parse("[triggers]\nlabels = { \"x\" = \"deploy\" }\n").is_err(),
            "unknown mode"
        );
    }

    /// The commented Claude, per-mode model and Claude Code examples in the template parse as
    /// written once uncommented.
    #[test]
    fn the_templates_claude_examples_parse() {
        let mut text = String::new();
        let mut on = false;
        for line in TEMPLATE.lines() {
            let bare = line.strip_prefix("# ").unwrap_or(line);
            if bare.starts_with('[') {
                on = bare.starts_with("[llm.anthropic")
                    || bare.starts_with("[llm.modes]")
                    || bare.starts_with("[agents.");
            }
            if on && line.starts_with("# ") {
                text.push_str(bare);
                text.push('\n');
            }
        }
        text.push_str("[modes.development]\nengine = \"claude_code\"\n[llm]\nprovider = \"anthropic\"\n");
        let config = parse(&text).unwrap_or_else(|e| panic!("{e}\n{text}"));
        let anthropic = config.llm.anthropic.as_ref().unwrap();
        assert_eq!(anthropic.model, "claude-opus-5-5");
        assert_eq!(anthropic.pricing.len(), 3);
        assert_eq!(config.llm.modes["triage"], "anthropic:claude-haiku-5-5");
        assert_eq!(config.llm.default_provider(), LlmBackend::Anthropic);
        assert_eq!(config.llm.embedder(), None, "Claude alone has no embedder");
        let claude_code = config.agents.claude_code.unwrap();
        assert_eq!(claude_code.auth, ronin_agents::ClaudeAuth::Login);
        assert_eq!(config.modes.development.engine.as_deref(), Some("claude_code"));
        let codex = config.agents.codex.unwrap();
        assert_eq!(codex.pricing.unwrap().output_per_mtok, 10.0);
        let gemini = config.agents.gemini.unwrap();
        assert_eq!(gemini.sandbox.as_deref(), Some("docker"));
        assert!(!gemini.trust_workspace);
        let copilot = config.agents.copilot.unwrap();
        assert_eq!(copilot.auth, ronin_agents::CopilotAuth::Login);
        assert_eq!(copilot.model.as_deref(), Some("auto"));
        assert!(copilot.allowed_commands.is_empty());
        let aider = config.agents.aider.unwrap();
        assert_eq!(aider.keys, vec![ronin_agents::AiderKey::Anthropic]);
        assert!(!aider.trust_repo_config);
    }

    #[test]
    fn the_default_provider_follows_what_is_configured() {
        let only_claude = parse("[llm.anthropic]\n").unwrap();
        assert_eq!(only_claude.llm.default_provider(), LlmBackend::Anthropic);
        let both = parse("[llm.anthropic]\n[llm.openai]\n").unwrap();
        assert_eq!(both.llm.default_provider(), LlmBackend::Openai);
        assert_eq!(both.llm.embedder(), Some(LlmBackend::Openai));
    }

    #[test]
    fn every_tracker_and_mode_section_parses() {
        let config = parse(
            r#"
[trackers]
default = "linear"
[trackers.azure_devops]
org_url = "https://dev.azure.com/acme"
project = "P"
[trackers.github]
repos = ["acme/api"]
[trackers.linear]
team = "ENG"
[[modes.triage.routes]]
name = "Identity"
owns = "login"
[modes.review]
max_comments = 5
"#,
        )
        .unwrap();
        assert_eq!(config.trackers.default, Some(TrackerKind::Linear));
        assert_eq!(config.trackers.github.unwrap().repos, vec!["acme/api"]);
        assert_eq!(config.modes.triage.routes[0].name, "Identity");
        assert_eq!(config.modes.review.max_comments, 5);
    }

    #[test]
    fn unknown_keys_are_errors() {
        let err = parse("[ronin]\ndata_dri = \"x\"\n").unwrap_err();
        assert!(err.contains("data_dri"), "{err}");
        let err = parse("[sned]\nmode = \"autonomous\"\n").unwrap_err();
        assert!(err.contains("sned"), "{err}");
    }

    #[test]
    fn the_shipped_config_toml_matches_the_template() {
        let shipped = include_str!("../../../config.toml");
        assert_eq!(
            shipped.replace("\r\n", "\n"),
            TEMPLATE,
            "regenerate config.toml from TEMPLATE"
        );
    }

    #[test]
    fn empty_config_is_valid() {
        let config = parse("").unwrap();
        assert_eq!(config.send.mode, ronin_core::policy::SendPolicy::DraftOnly);
    }
}
