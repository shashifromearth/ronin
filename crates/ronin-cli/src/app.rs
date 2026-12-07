//! Turns `config.toml` plus secrets into `Services` and a `Scheduler`.
//!
//! Every provider is optional. What cannot be built (no token, no section) is skipped with a
//! note; the commands that need it fail with a clear message, and the rest keep working (you can
//! review drafts without an LLM key, for example). `ronin config check` prints the notes.

use std::collections::BTreeMap;
use std::sync::Arc;

use async_trait::async_trait;
use ronin_agents::{AiderAgent, AiderKey, ClaudeCodeAgent, CodexAgent, CopilotAgent, GeminiAgent};
use ronin_core::context::Services;
use ronin_core::mode::ModeKind;
use ronin_core::policy::SendPolicy;
use ronin_core::secret::{Redactor, Secret, SecretStore};
use ronin_core::traits::llm::{ChatRequest, ChatResponse, LlmKind, LlmProvider};
use ronin_core::traits::memory::Memory;
use ronin_core::traits::mode::AgentMode;
use ronin_core::traits::store::NoSqlStore;
use ronin_core::traits::trigger::TriggerSource;
use ronin_core::{Result, RoninError};
use ronin_memory::{FileIndex, FileStore, HybridMemory};
use ronin_modes::{AnalysisMode, DevelopmentMode, ReviewMode, StatusReporterMode, TriageMode};
use ronin_scheduler::{ModeResolver, Scheduler, Triggers};
use ronin_scm::{GitHubScm, LocalGit};

use crate::config::{Loaded, MemoryBackend, StoreBackend};
use crate::secrets::Secrets;

/// One built-up Ronin: what every command works with.
pub struct App {
    pub loaded: Loaded,
    pub secrets: Secrets,
    pub services: Arc<Services>,
    pub scheduler: Arc<Scheduler>,
    /// What was not configured, for `config check` and `-v`.
    pub notes: Vec<String>,
}

/// Stands in when no LLM is configured, so commands that need none still work.
struct NoLlm {
    reason: String,
    dimensions: usize,
}

#[async_trait]
impl LlmProvider for NoLlm {
    fn kind(&self) -> LlmKind {
        LlmKind::OpenAi
    }

    fn default_model(&self) -> &str {
        "unconfigured"
    }

    async fn complete(&self, _request: ChatRequest) -> Result<ChatResponse> {
        Err(RoninError::Config(self.reason.clone()))
    }

    // Memory falls back to keyword recall rather than failing.
    async fn embed(&self, _texts: &[String]) -> Result<Vec<Vec<f32>>> {
        Err(RoninError::Unsupported(self.reason.clone()))
    }

    fn embedding_dimensions(&self) -> usize {
        self.dimensions
    }
}

impl App {
    pub async fn build(loaded: Loaded, send_override: Option<SendPolicy>) -> Result<Self> {
        let config = &loaded.config;
        let secrets = Secrets::new(Some(&loaded.dotenv_path()), config.ronin.keyring)?
            .with_github_cli(config.ronin.github_cli_login);
        let mut notes = Vec::new();
        let mut redactor = Redactor::new();
        let mut secret = async |name: &str| -> Result<Option<Secret>> {
            let value = secrets.get(name).await?;
            if let Some(v) = &value {
                redactor.add_secret(v);
            }
            Ok(value)
        };

        // Resolve every secret first, so the redactor knows all of them before anything logs.
        let openai_key = secret("openai_api_key").await?;
        let anthropic_key = secret("anthropic_api_key").await?;
        let gemini_key = secret("gemini_api_key").await?;
        let copilot_token = secret("copilot_github_token").await?;
        let jira_token = secret("jira_token").await?;
        let github_token = secret("github_token").await?;
        let ado_pat = secret("azure_devops_pat").await?;
        let linear_key = secret("linear_api_key").await?;
        let slack_token = secret("slack_bot_token").await?;
        let mongo_uri = secret("mongo_uri").await?;
        let qdrant_key = secret("qdrant_api_key").await?;
        let _api_token = secret("api_token").await?;

        // LLM: every configured provider behind one router. `provider` is the default,
        // `embeddings` embeds memories, `[llm.modes]` picks a model per mode.
        let llm_config = &config.llm;
        let mut providers: BTreeMap<String, Arc<dyn LlmProvider>> = BTreeMap::new();
        if let Some(openai) = &llm_config.openai {
            match ronin_llm::OpenAiLlm::new(openai.clone(), openai_key.clone()) {
                Ok(llm) => {
                    providers.insert("openai".into(), Arc::new(llm));
                }
                Err(e) => notes.push(format!("OpenAI unavailable: {e}")),
            }
        }
        if let Some(anthropic) = &llm_config.anthropic {
            match ronin_llm::AnthropicLlm::new(anthropic.clone(), anthropic_key.clone()) {
                Ok(llm) => {
                    providers.insert("anthropic".into(), Arc::new(llm));
                }
                Err(e) => notes.push(format!("Claude unavailable: {e}")),
            }
        }
        let default = llm_config.default_provider().as_str();
        let embedder = llm_config.embedder().map(|e| e.as_str().to_string()).filter(|e| {
            let ok = providers.contains_key(e);
            if !ok {
                notes.push(format!(
                    "no embeddings: [llm.{e}] is not available; memory recalls by keyword only"
                ));
            }
            ok
        });
        let router = if providers.contains_key(default) {
            match ronin_llm::LlmRouter::new(default, embedder, providers) {
                Ok(router) => Some(router),
                Err(e) => {
                    notes.push(format!("LLM unavailable: {e}"));
                    None
                }
            }
        } else {
            None
        };
        let mut mode_models = Vec::new();
        for (mode, model) in &llm_config.modes {
            match (mode.parse::<ModeKind>(), &router) {
                (Err(_), _) => notes.push(format!("[llm.modes] `{mode}` is not a mode; ignored")),
                (Ok(_), Some(router)) if !router.accepts(model) => {
                    notes.push(format!("[llm.modes] {mode} = \"{model}\" cannot be routed; ignored"));
                }
                (Ok(kind), _) => mode_models.push((kind, model.clone())),
            }
        }
        let llm: Arc<dyn LlmProvider> = match router {
            Some(router) => Arc::new(router),
            None => {
                let reason = if llm_config.openai.is_none() && llm_config.anthropic.is_none() {
                    "no LLM configured: add [llm.anthropic] or [llm.openai] to config.toml".to_string()
                } else {
                    format!("no usable [llm.{default}]: see `ronin config check`")
                };
                notes.push(reason.clone());
                Arc::new(NoLlm { reason, dimensions: 0 })
            }
        };

        // Store.
        let store: Arc<dyn NoSqlStore> = match config.store.backend {
            StoreBackend::Local => Arc::new(FileStore::open(loaded.store_path())?),
            StoreBackend::Mongo => mongo_store(&loaded, mongo_uri).await?,
        };

        // Memory.
        let memory: Arc<dyn Memory> = match config.memory.backend {
            MemoryBackend::Local => {
                let index = Arc::new(FileIndex::open(loaded.memory_path()).await?);
                Arc::new(HybridMemory::new(llm.clone(), index.clone(), index).with_config(config.memory.hybrid.clone()))
            }
            MemoryBackend::Qdrant => qdrant_memory(&loaded, llm.clone(), qdrant_key)?,
        };

        let mut services = Services::new(llm, memory, store).with_breaker_config(config.breakers.clone());
        for (kind, model) in mode_models {
            services = services.with_mode_model(kind, model);
        }

        // Coding agents: an engine for the modes that change code.
        if let Some(claude_code) = &config.agents.claude_code {
            match ClaudeCodeAgent::new(claude_code.clone(), anthropic_key.clone()) {
                Ok(agent) => services = services.with_agent(Arc::new(agent)),
                Err(e) => notes.push(format!("Claude Code unavailable: {e}")),
            }
        }
        if let Some(codex) = &config.agents.codex {
            match CodexAgent::new(codex.clone(), openai_key.clone()) {
                Ok(agent) => services = services.with_agent(Arc::new(agent)),
                Err(e) => notes.push(format!("Codex unavailable: {e}")),
            }
        }
        if let Some(gemini) = &config.agents.gemini {
            match GeminiAgent::new(gemini.clone(), gemini_key) {
                Ok(agent) => services = services.with_agent(Arc::new(agent)),
                Err(e) => notes.push(format!("Gemini CLI unavailable: {e}")),
            }
        }
        if let Some(copilot) = &config.agents.copilot {
            // The agent's token must not be Ronin's own, which can push and open pull requests.
            let reused = copilot.auth == ronin_agents::CopilotAuth::ApiKey
                && matches!((&copilot_token, &github_token), (Some(c), Some(g)) if c.expose() == g.expose());
            if reused {
                notes.push(
                    "Copilot CLI unavailable: copilot_github_token is the same token as github_token; give Copilot \
                     its own fine-grained token with only the \"Copilot Requests\" permission"
                        .into(),
                );
            } else {
                match CopilotAgent::new(copilot.clone(), copilot_token) {
                    Ok(agent) => services = services.with_agent(Arc::new(agent)),
                    Err(e) => notes.push(format!("Copilot CLI unavailable: {e}")),
                }
            }
        }
        if let Some(aider) = &config.agents.aider {
            let key = |k: AiderKey| match k {
                AiderKey::Openai => openai_key.clone(),
                AiderKey::Anthropic => anthropic_key.clone(),
            };
            match AiderAgent::new(aider.clone(), key) {
                Ok(agent) => services = services.with_agent(Arc::new(agent)),
                Err(e) => notes.push(format!("Aider unavailable: {e}")),
            }
        }
        if let Some(engine) = config.modes.development.engine.as_deref()
            && engine != "builtin"
            && services.agent(engine).is_err()
        {
            notes.push(format!(
                "[modes.development] engine = \"{engine}\", but no such coding agent is available: add [agents.{engine}]"
            ));
        }

        // Trackers: any of them, side by side; `ronin tasks pull --tracker` picks one.
        let trackers = &config.trackers;
        if trackers.jira.is_none()
            && trackers.azure_devops.is_none()
            && trackers.github.is_none()
            && trackers.linear.is_none()
        {
            notes.push(
                "no issue tracker configured: add [trackers.jira], [trackers.azure_devops], [trackers.github] or [trackers.linear]"
                    .into(),
            );
        }
        let missing =
            |what: &str, name: &str| format!("{what} configured but no {name} secret: `ronin secrets set {name}`");
        match (&trackers.jira, jira_token.clone()) {
            (Some(jira), Some(token)) => match ronin_trackers::JiraTracker::new(jira.clone(), token) {
                Ok(tracker) => services = services.with_tracker(Arc::new(tracker)),
                Err(e) => notes.push(format!("Jira unavailable: {e}")),
            },
            (Some(_), None) => notes.push(missing("Jira", "jira_token")),
            (None, _) => {}
        }
        match (&trackers.azure_devops, ado_pat) {
            (Some(ado), _) if ado.auth == ronin_trackers::AzureAuth::AzureCli => {
                let az = crate::logins::program("az").to_string_lossy().into_owned();
                let tokens = Arc::new(ronin_trackers::AzureCliToken::with_program(az, ado.tenant.clone()));
                match ronin_trackers::AzureDevOpsTracker::with_token_source(ado.clone(), tokens) {
                    Ok(tracker) => services = services.with_tracker(Arc::new(tracker)),
                    Err(e) => notes.push(format!("Azure DevOps unavailable: {e}")),
                }
            }
            (Some(ado), Some(pat)) => match ronin_trackers::AzureDevOpsTracker::new(ado.clone(), pat) {
                Ok(tracker) => services = services.with_tracker(Arc::new(tracker)),
                Err(e) => notes.push(format!("Azure DevOps unavailable: {e}")),
            },
            (Some(_), None) => notes.push(missing("Azure DevOps", "azure_devops_pat")),
            (None, _) => {}
        }
        match (&trackers.github, github_token.clone()) {
            (Some(github), Some(token)) => match ronin_trackers::GitHubIssuesTracker::new(github.clone(), token) {
                Ok(tracker) => services = services.with_tracker(Arc::new(tracker)),
                Err(e) => notes.push(format!("GitHub Issues unavailable: {e}")),
            },
            (Some(_), None) => notes.push(missing("GitHub Issues", "github_token")),
            (None, _) => {}
        }
        match (&trackers.linear, linear_key) {
            (Some(linear), Some(key)) => match ronin_trackers::LinearTracker::new(linear.clone(), key) {
                Ok(tracker) => services = services.with_tracker(Arc::new(tracker)),
                Err(e) => notes.push(format!("Linear unavailable: {e}")),
            },
            (Some(_), None) => notes.push(missing("Linear", "linear_api_key")),
            (None, _) => {}
        }

        // SCM: local git always; GitHub when configured.
        let mut local = config.scm.local.clone();
        local.workspace = loaded.resolve(&local.workspace);
        services = services.with_scm(Arc::new(LocalGit::new(local.clone())?));
        match (&config.scm.github, github_token.clone()) {
            (Some(github), Some(token)) => match GitHubScm::new(github.clone(), token, LocalGit::new(local)?) {
                Ok(scm) => services = services.with_scm(Arc::new(scm)),
                Err(e) => notes.push(format!("GitHub unavailable: {e}")),
            },
            (Some(_), None) => {
                notes.push("GitHub configured but no github_token secret: `ronin secrets set github_token`".into());
            }
            (None, _) => {}
        }

        // Triggers: labels and comments on GitHub that queue runs.
        let mut trigger_sources: Vec<Arc<dyn TriggerSource>> = Vec::new();
        if let Some(github) = &config.triggers.github {
            let mut github = github.clone();
            if let Some(tracker) = &trackers.github {
                if github.repos.is_empty() {
                    github.repos = tracker.repos.clone();
                }
                if github.api_url == ronin_trackers::GitHubTriggersConfig::default().api_url {
                    github.api_url = tracker.api_url.clone();
                }
            }
            match (&trackers.github, github_token.clone()) {
                (None, _) => notes.push("GitHub triggers need [trackers.github] to read the issues they name".into()),
                (Some(_), None) => notes.push(missing("GitHub triggers", "github_token")),
                (Some(_), Some(token)) => match ronin_trackers::GitHubTriggers::new(github, token) {
                    Ok(source) => trigger_sources.push(Arc::new(source)),
                    Err(e) => notes.push(format!("GitHub triggers unavailable: {e}")),
                },
            }
        }

        // Channels.
        match (&config.comm.slack, slack_token) {
            (Some(slack), Some(token)) => match ronin_comm::SlackComm::new(slack.clone(), token) {
                Ok(channel) => services = services.with_channel(Arc::new(channel)),
                Err(e) => notes.push(format!("Slack unavailable: {e}")),
            },
            (Some(_), None) => {
                notes
                    .push("Slack configured but no slack_bot_token secret: `ronin secrets set slack_bot_token`".into());
            }
            (None, _) => {}
        }

        // Comment channels: drafts on tickets and PRs, released by a human like any message.
        if config.comm.jira_comments
            && let (Some(jira), Some(token)) = (&trackers.jira, jira_token)
        {
            let comments = ronin_comm::JiraCommentsConfig {
                base_url: jira.base_url.clone(),
                cloud: jira.deployment == ronin_trackers::JiraDeployment::Cloud,
                email: jira.email.clone(),
                http: jira.http.clone(),
            };
            match ronin_comm::JiraComments::new(comments, token) {
                Ok(channel) => services = services.with_channel(Arc::new(channel)),
                Err(e) => notes.push(format!("Jira comments unavailable: {e}")),
            }
        }
        let github_api = config
            .scm
            .github
            .as_ref()
            .map(|g| g.api_url.clone())
            .or_else(|| trackers.github.as_ref().map(|g| g.api_url.clone()));
        if config.comm.github_comments
            && let (Some(api_url), Some(token)) = (github_api, github_token)
        {
            let comments = ronin_comm::GitHubCommentsConfig {
                api_url,
                ..Default::default()
            };
            match ronin_comm::GitHubComments::new(comments, token) {
                Ok(channel) => services = services.with_channel(Arc::new(channel)),
                Err(e) => notes.push(format!("GitHub comments unavailable: {e}")),
            }
        }

        let mut send = config.send.clone();
        if let Some(mode) = send_override {
            send.mode = mode;
        }
        if send.mode == SendPolicy::Autonomous {
            tracing::warn!("send policy is AUTONOMOUS: drafts are sent without a human approval");
        }
        let services = Arc::new(services.with_send_policy(send).with_redactor(redactor));

        let modes = config.modes.clone();
        let resolver: ModeResolver = Arc::new(move |kind| -> Option<Arc<dyn AgentMode>> {
            Some(match kind {
                ModeKind::StatusReporter => Arc::new(StatusReporterMode::new()),
                ModeKind::Development | ModeKind::BugFix | ModeKind::Tester | ModeKind::Docs => {
                    Arc::new(DevelopmentMode::try_for(kind)?.with_config(modes.development.clone()))
                }
                ModeKind::Analysis => Arc::new(AnalysisMode::new().with_config(modes.analysis.clone())),
                ModeKind::Review => Arc::new(ReviewMode::new().with_config(modes.review.clone())),
                ModeKind::Triage => Arc::new(TriageMode::new().with_config(modes.triage.clone())),
            })
        });
        // Run locks live next to the state, so `serve` and `run --wait` on one machine see each
        // other's live runs.
        let mut scheduler = Scheduler::new(services.clone(), resolver, config.scheduler.clone())
            .with_run_locks(loaded.data_dir().join("locks"))
            .with_autopilot(loaded.data_dir().join("autopilot.json"))
            .with_sleep(loaded.data_dir().join("sleep.json"));
        if !trigger_sources.is_empty() {
            let triggers = config.triggers.to_config(&config.budget)?;
            scheduler = scheduler.with_triggers(Triggers::new(trigger_sources, triggers));
        }
        let scheduler = Arc::new(scheduler);
        Ok(Self {
            loaded,
            secrets,
            services,
            scheduler,
            notes,
        })
    }

    /// The human acting: `--as`, else `[ronin] actor`, else the OS user.
    pub fn actor(&self, explicit: Option<&str>) -> Result<String> {
        let name = explicit
            .map(str::to_string)
            .or_else(|| self.loaded.config.ronin.actor.clone())
            .or_else(|| std::env::var("USERNAME").ok())
            .or_else(|| std::env::var("USER").ok())
            .map(|n| n.trim().to_string())
            .filter(|n| !n.is_empty());
        name.ok_or_else(|| RoninError::Config("who is approving? pass --as NAME or set [ronin] actor".into()))
    }
}

#[cfg(feature = "mongo")]
async fn mongo_store(loaded: &Loaded, uri: Option<Secret>) -> Result<Arc<dyn NoSqlStore>> {
    let uri = uri.ok_or_else(|| RoninError::Config("store.backend = \"mongo\" needs the mongo_uri secret".into()))?;
    let config = ronin_memory::MongoConfig {
        uri,
        database: loaded.config.store.mongo.database.clone(),
    };
    Ok(Arc::new(ronin_memory::MongoNoSql::connect(&config).await?))
}

#[cfg(not(feature = "mongo"))]
async fn mongo_store(_loaded: &Loaded, _uri: Option<Secret>) -> Result<Arc<dyn NoSqlStore>> {
    Err(RoninError::Config(
        "this ronin was built without the `mongo` feature".into(),
    ))
}

#[cfg(feature = "qdrant")]
fn qdrant_memory(loaded: &Loaded, llm: Arc<dyn LlmProvider>, api_key: Option<Secret>) -> Result<Arc<dyn Memory>> {
    if llm.embedding_dimensions() == 0 {
        return Err(RoninError::Config(
            "memory.backend = \"qdrant\" needs an embeddings provider: configure [llm.openai] (or set llm.embeddings)"
                .into(),
        ));
    }
    let section = &loaded.config.memory.qdrant;
    let config = ronin_memory::QdrantConfig {
        url: section.url.clone(),
        collection: section.collection.clone(),
        api_key,
        timeout_secs: section.timeout_secs,
        bm25: section.bm25,
    };
    let qdrant = Arc::new(ronin_memory::QdrantMemory::connect(config)?);
    Ok(Arc::new(
        HybridMemory::new(llm, qdrant.clone(), qdrant).with_config(loaded.config.memory.hybrid.clone()),
    ))
}

#[cfg(not(feature = "qdrant"))]
fn qdrant_memory(_loaded: &Loaded, _llm: Arc<dyn LlmProvider>, _api_key: Option<Secret>) -> Result<Arc<dyn Memory>> {
    Err(RoninError::Config(
        "this ronin was built without the `qdrant` feature".into(),
    ))
}
