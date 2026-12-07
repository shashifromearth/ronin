//! `ronin`: an autonomous software engineer that drafts, and a human who merges or sends.
//!
//! Exit codes: 0 ok · 1 error · 2 usage · 3 run blocked (needs a human) · 4 run failed ·
//! 5 run cancelled · 130 interrupted.

// The doc comments below are clap's --help text, where `[send]` names a config section and URLs
// are examples, not links.
#![allow(rustdoc::broken_intra_doc_links, rustdoc::bare_urls)]

mod app;
mod config;
mod logins;
mod parts;
mod secrets;
mod setup;
mod telemetry;
use ronin_core::timeline_text as timeline_view;

use std::io::{IsTerminal, Read};
use std::path::PathBuf;
use std::process::ExitCode;
use std::time::Duration;

use clap::{Args, Parser, Subcommand};
use ronin_core::audit::{Actor, AuditAction, AuditEntry};
use ronin_core::budget::Usd;
use ronin_core::draft::{Draft, DraftStatus, DraftTarget};
use ronin_core::ids::{DraftId, RunId};
use ronin_core::mode::ModeKind;
use ronin_core::policy::{Approval, SendPolicy};
use ronin_core::repo::ScmKind;
use ronin_core::run::{Run, RunState};
use ronin_core::secret::{Secret, SecretStore};
use ronin_core::task::{TaskQuery, TaskStatus, TrackerKind};
use ronin_core::traits::store::{ArtifactFilter, DraftFilter, RunFilter, TaskFilter};
use ronin_core::{Result, RoninError};
use ronin_scheduler::{RunRequest, resolve_task};
use serde::Serialize;
use serde_json::json;

use crate::app::App;

#[derive(Debug, Parser)]
#[command(
    name = "ronin",
    version,
    about = "An autonomous software engineer. Everything it sends is a draft until a human approves."
)]
struct Cli {
    /// Config file [default: ./config.toml, else the one `ronin setup` wrote for you].
    #[arg(long, global = true, env = "RONIN_CONFIG", value_name = "PATH")]
    config: Option<PathBuf>,
    /// Override [send] mode for this invocation: draft_only, allow_list or autonomous.
    #[arg(long, global = true, value_name = "POLICY")]
    send_policy: Option<SendPolicy>,
    /// Machine-readable output.
    #[arg(long, global = true)]
    json: bool,
    /// More logging (-v info, -vv debug). RUST_LOG overrides.
    #[arg(short, long, global = true, action = clap::ArgAction::Count)]
    verbose: u8,
    /// Export traces to this OpenTelemetry collector (OTLP/HTTP), e.g. http://localhost:4318.
    /// The standard OTEL_EXPORTER_OTLP_ENDPOINT works too.
    #[arg(long, global = true, env = "RONIN_OTLP_ENDPOINT", value_name = "URL")]
    otlp_endpoint: Option<String>,
    #[command(subcommand)]
    command: Command,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// First run on one screen: setup finds your repository, sign-ins (GitHub CLI, Azure CLI),
    /// API keys, coding agents and a local Ollama, proposes a config, and asks only for what is
    /// missing. Enter accepts; nothing is written before that.
    Setup {
        /// Take the proposal without a question; missing keys are listed to set later.
        #[arg(long, short = 'y')]
        yes: bool,
        /// Only print what was found (sign-ins, keys, agents, models) and write nothing. For the
        /// desktop app; with --json, as JSON.
        #[arg(long, hide = true, conflicts_with = "yes")]
        detect: bool,
    },
    /// Write the full commented config.toml template here and create the data directory.
    Init {
        #[arg(long)]
        force: bool,
    },
    /// Inspect and validate the configuration.
    #[command(subcommand)]
    Config(ConfigCmd),
    /// Store credentials in the OS keyring (never in config.toml).
    #[command(subcommand)]
    Secrets(SecretsCmd),
    /// Pull and list tasks from issue trackers.
    #[command(subcommand)]
    Tasks(TasksCmd),
    /// Queue a run of one mode for one task, optionally waiting for it here.
    Run(RunArgs),
    /// List, inspect, cancel and requeue runs.
    #[command(subcommand)]
    Runs(RunsCmd),
    /// Review outbound drafts: nothing leaves Ronin until a human approves.
    #[command(subcommand)]
    Drafts(DraftsCmd),
    /// Pull request actions that need a human.
    #[command(subcommand)]
    Pr(PrCmd),
    /// Run the scheduler (and optionally the HTTP API and dashboard) until Ctrl-C.
    Serve {
        /// Also serve the API and web dashboard.
        #[arg(long)]
        api: bool,
        /// API address [default: [api] bind, 127.0.0.1:7878].
        #[arg(long, value_name = "ADDR")]
        bind: Option<std::net::SocketAddr>,
        /// Serve the API only; another process runs the queue.
        #[arg(long, requires = "api")]
        no_scheduler: bool,
        /// Stop (gracefully) when stdin closes: for an app that starts Ronin and holds its stdin,
        /// so Ronin never outlives it, crash included.
        #[arg(long, hide = true)]
        exit_with_stdin: bool,
    },
    /// Terminal UI: watch runs, approve and send drafts.
    Tui {
        /// Who is deciding [default: [ronin] actor, else the OS user].
        #[arg(long = "as", value_name = "NAME")]
        actor: Option<String>,
    },
    /// The tamper-evident audit log.
    #[command(subcommand)]
    Audit(AuditCmd),
    /// Labels and comments on GitHub that queue runs (`ronin:fix`, `/ronin fix`).
    #[command(subcommand)]
    Triggers(TriggersCmd),
    /// Autopilot: work through the tasks assigned to you, one after another, while you're away.
    /// Draft PRs only, as always. Runs inside `ronin serve` (or Ronin Desktop).
    #[command(subcommand)]
    Autopilot(AutopilotCmd),
    /// Put Ronin to sleep: nothing starts (queued, planned, Autopilot) and nothing is polled until
    /// it wakes, at --until or with `ronin wake`. The run working now finishes, unless
    /// --stop-current (it goes back to the queue and carries on after waking).
    Sleep {
        /// Wake up at this local time (`09:00` is the next 09:00, `2026-12-08 09:00`, RFC 3339).
        /// Default: until woken.
        #[arg(long, value_name = "TIME")]
        until: Option<String>,
        #[arg(long)]
        stop_current: bool,
    },
    /// Wake Ronin up: queued and planned runs start again, Autopilot carries on.
    Wake,
    /// What this install uses: model, trackers, engine, where each key comes from, and which
    /// optional parts are on. Reads only (`ronin config check` tries the connections).
    Status,
    /// Turn an optional part on. Edits the config in place and keeps its comments.
    Enable {
        #[arg(value_enum)]
        part: parts::Part,
    },
    /// Turn an optional part off. Edits the config in place and keeps its comments.
    Disable {
        #[arg(value_enum)]
        part: parts::Part,
    },
    /// Serve Ronin to your AI assistant over MCP (stdio): tickets, runs, timelines, memory, and
    /// handing it a ticket. Add it to Claude Code, Cursor, VS Code… as `ronin mcp`.
    Mcp {
        /// Offer only the tools that change nothing [default: [mcp] read_only].
        #[arg(long)]
        read_only: bool,
    },
}

#[derive(Debug, Subcommand)]
enum ConfigCmd {
    /// Validate config and secrets, and check every configured service is reachable.
    Check,
    /// Show the effective configuration (no secret values).
    Show,
}

#[derive(Debug, Subcommand)]
enum SecretsCmd {
    /// Store a secret in the OS keyring. Reads the value from a prompt, or stdin when piped.
    Set { name: String },
    /// Remove a secret from the OS keyring.
    Delete { name: String },
    /// Which secrets are set, and where from. Never the values.
    List,
}

#[derive(Debug, Subcommand)]
enum TasksCmd {
    /// Fetch tasks from a tracker and store them.
    Pull {
        #[arg(long)]
        tracker: Option<TrackerKind>,
        #[arg(long)]
        project: Option<String>,
        /// Raw tracker query: JQL (Jira), WIQL (Azure DevOps), issue search (GitHub), free text or a
        /// JSON IssueFilter (Linear).
        #[arg(long, value_name = "QUERY")]
        query: Option<String>,
        #[arg(long)]
        assignee: Option<String>,
        /// Repeatable: todo, in_progress, in_review, done, …
        #[arg(long = "status")]
        statuses: Vec<TaskStatus>,
        #[arg(long = "label")]
        labels: Vec<String>,
        #[arg(long, default_value_t = 50)]
        limit: usize,
    },
    /// Stored tasks, most recently updated first.
    List {
        #[arg(long, default_value_t = 50)]
        limit: usize,
    },
    /// One task in full.
    Show {
        key: String,
        #[arg(long)]
        tracker: Option<TrackerKind>,
        /// Fetch it fresh from the tracker.
        #[arg(long)]
        refresh: bool,
    },
    /// How Ronin worked a task, start to finish: every run with its input, phases and spend,
    /// then each step in order — plan, agent attempts, test stages, commit, push, PR, approvals
    /// and what happened to the PR afterwards.
    Timeline {
        /// Task key (PROJ-42) or id (task_…).
        key: String,
    },
    /// Every task Ronin worked on, most recent first, with its outcome, time and cost.
    History {
        /// Only tasks whose key, title, repo or assignee contains this.
        #[arg(long, short)]
        query: Option<String>,
        /// not_started, queued, running, blocked, failed, cancelled, reported, delivered,
        /// pr_open, merged, pr_closed.
        #[arg(long)]
        outcome: Option<ronin_core::timeline::Outcome>,
        /// Only tasks with a run in this mode.
        #[arg(long)]
        mode: Option<ModeKind>,
        /// Only tasks active since: 7d, 24h, 30m, 2026-11-01 or an RFC 3339 time.
        #[arg(long)]
        since: Option<String>,
        /// Include tasks Ronin pulled but never ran.
        #[arg(long)]
        all: bool,
        #[arg(long, default_value_t = 50)]
        limit: usize,
    },
}

#[derive(Debug, Args)]
struct RunArgs {
    /// Task key, e.g. PROJ-42.
    key: String,
    /// development, bug_fix, tester, docs (change code, open draft PRs); analysis, review,
    /// triage, status_reporter (read-only; draft reports and comments).
    #[arg(long, short)]
    mode: ModeKind,
    #[arg(long)]
    tracker: Option<TrackerKind>,
    /// The question or instruction for this run (StatusReporter: what to report; Review: a PR
    /// such as owner/name#17 or `branch feature/x`).
    #[arg(long)]
    ask: Option<String>,
    /// Where the status card is drafted, e.g. slack:#eng or slack:C0123ABCD.
    #[arg(long, value_name = "CHANNEL:ADDRESS")]
    reply_to: Option<DraftTarget>,
    /// Plan and draft, but never commit, push, open PRs or send.
    #[arg(long)]
    dry_run: bool,
    /// You approve changes to sensitive areas (auth, payments, infra, migrations…) for this
    /// run. Recorded in the audit log under your name. Requires --wait.
    #[arg(long, requires = "wait")]
    allow_sensitive: bool,
    /// Cost cap for this run, in USD.
    #[arg(long, value_name = "USD")]
    budget_usd: Option<f64>,
    /// LLM call cap for this run.
    #[arg(long, value_name = "N")]
    max_calls: Option<u32>,
    /// Run it here and now, and print the status card. Otherwise `ronin serve` picks it up.
    #[arg(long)]
    wait: bool,
    /// Start no earlier than this local time: `15:00` (today, or tomorrow once it has passed),
    /// `2026-12-24 09:30`, or RFC 3339. `ronin serve` starts it then, or as soon as it runs again.
    #[arg(long, value_name = "TIME", conflicts_with = "wait")]
    at: Option<String>,
    /// Re-fetch the task from its tracker first.
    #[arg(long)]
    refresh: bool,
    /// Your name for --allow-sensitive [default: [ronin] actor, else the OS user].
    #[arg(long = "as", value_name = "NAME")]
    actor: Option<String>,
}

#[derive(Debug, Subcommand)]
enum RunsCmd {
    /// Newest first.
    List {
        /// Repeatable: queued, executing, blocked, completed, failed, …
        #[arg(long = "state")]
        states: Vec<RunState>,
        #[arg(long)]
        task: Option<String>,
        #[arg(long, default_value_t = 30)]
        limit: usize,
    },
    /// A run's summary, steps, artifacts and drafts. IDs may be abbreviated.
    Show {
        id: String,
    },
    Cancel {
        id: String,
    },
    /// Put a blocked or paused run back in the queue; finished steps replay for free.
    Requeue {
        id: String,
        #[arg(long, default_value = "requeued by a human")]
        reason: String,
    },
}

#[derive(Debug, Subcommand)]
enum DraftsCmd {
    /// Pending, approved and failed drafts (everything with --all).
    List {
        #[arg(long)]
        all: bool,
        #[arg(long, default_value_t = 50)]
        limit: usize,
    },
    Show {
        id: String,
    },
    /// Approve the exact current text. Any later edit voids the approval.
    Approve {
        id: String,
        #[arg(long)]
        note: Option<String>,
        /// Send right after approving.
        #[arg(long)]
        send: bool,
        #[arg(long = "as", value_name = "NAME")]
        actor: Option<String>,
    },
    Reject {
        id: String,
        #[arg(long)]
        note: Option<String>,
        #[arg(long = "as", value_name = "NAME")]
        actor: Option<String>,
    },
    /// Send an approved draft.
    Send {
        id: String,
        #[arg(long = "as", value_name = "NAME")]
        actor: Option<String>,
    },
}

#[derive(Debug, Subcommand)]
enum PrCmd {
    /// Promote a draft PR to ready for review. Ronin never does this on its own.
    MarkReady {
        /// https://github.com/acme/api/pull/17, acme/api#17 or github:acme/api#17
        pr: String,
        #[arg(long = "as", value_name = "NAME")]
        actor: Option<String>,
    },
    /// Ask the code host about every PR Ronin opened that is not merged or closed yet, and record
    /// what changed (ready, checks, review, merged, closed) on the task timelines. `ronin serve`
    /// does this on its own every `scheduler.pr_sync_secs`.
    Sync,
}

#[derive(Debug, Subcommand)]
enum AutopilotCmd {
    /// Turn it on (or change its settings while on). It keeps working until turned off.
    On {
        /// How often to check for tasks while idle: 15m, 30m, 1h, 2h… (15 minutes to 12 hours).
        /// It also checks right after each task.
        #[arg(long, value_name = "DURATION")]
        every: Option<String>,
        /// Turn off at this local time (`2026-12-14 18:00`, `18:00`, RFC 3339). Default: never.
        #[arg(long, value_name = "TIME")]
        until: Option<String>,
        /// Tasks a day at most.
        #[arg(long, value_name = "N")]
        max_tasks: Option<u32>,
        /// Cost a day at most, in USD.
        #[arg(long, value_name = "USD")]
        max_cost: Option<f64>,
        /// Runs per task before leaving it for a person.
        #[arg(long, value_name = "N")]
        max_tries: Option<u32>,
        /// Only tasks with this label.
        #[arg(long, value_name = "LABEL")]
        only_label: Option<String>,
        /// Whose tasks, as the tracker names them [default: [ronin] actor, else the OS user].
        #[arg(long, value_name = "NAME")]
        assignee: Option<String>,
        #[arg(long)]
        tracker: Option<TrackerKind>,
        /// Start tasks only between these local times: `08:00-20:00` (`any`: around the clock).
        #[arg(long, value_name = "FROM-TO")]
        hours: Option<String>,
        /// Start tasks only Monday to Friday.
        #[arg(long, conflicts_with = "every_day")]
        weekdays: bool,
        /// Start tasks any day of the week (undoes --weekdays).
        #[arg(long)]
        every_day: bool,
    },
    /// Turn it off. The task it is on finishes, unless --stop-current.
    Off {
        #[arg(long)]
        stop_current: bool,
    },
    /// Where it stands and what it did since it was turned on.
    Status,
}

#[derive(Debug, Subcommand)]
enum TriggersCmd {
    /// What would trigger a run right now, and why or why not. Queues and records nothing.
    Check,
    /// Poll once and queue the runs asked for: what `ronin serve` does every `[triggers]
    /// poll_secs`.
    Poll {
        /// Also run what was queued, here, one at a time (from cron, without `ronin serve`).
        #[arg(long)]
        run: bool,
    },
}

#[derive(Debug, Subcommand)]
enum AuditCmd {
    /// Recompute the hash chain from the first entry.
    Verify,
    /// The latest entries.
    Tail {
        #[arg(short = 'n', long, default_value_t = 20)]
        lines: u64,
        /// Keep printing new entries.
        #[arg(short, long)]
        follow: bool,
    },
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    // Held to the end of `main`: dropping it flushes the last spans.
    let _telemetry = match init_logging(
        cli.verbose,
        matches!(cli.command, Command::Tui { .. }),
        cli.otlp_endpoint.as_deref(),
    ) {
        Ok(guard) => guard,
        Err(e) => {
            eprintln!("error: {e}");
            return ExitCode::from(2);
        }
    };
    let runtime = match tokio::runtime::Builder::new_multi_thread().enable_all().build() {
        Ok(rt) => rt,
        Err(e) => {
            eprintln!("error: cannot start the async runtime: {e}");
            return ExitCode::FAILURE;
        }
    };
    match runtime.block_on(dispatch(cli)) {
        Ok(code) => code,
        Err(e) => {
            eprintln!("error: {e}");
            ExitCode::FAILURE
        }
    }
}

fn init_logging(verbose: u8, tui: bool, otlp: Option<&str>) -> std::result::Result<Option<telemetry::Guard>, String> {
    use tracing_subscriber::layer::SubscriberExt;
    use tracing_subscriber::util::SubscriberInitExt;
    use tracing_subscriber::{EnvFilter, Layer};
    let default = match (tui, verbose) {
        (true, _) => "off",
        (false, 0) => "warn",
        (false, 1) => "info,ronin=info",
        (false, 2) => "debug,hyper=info,reqwest=info,h2=info,tonic=info",
        (false, _) => "trace",
    };
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new(default));
    let console = tracing_subscriber::fmt::layer()
        .with_writer(std::io::stderr)
        .with_target(false)
        .with_filter(filter);
    let endpoint = telemetry::endpoint(otlp, |k| std::env::var(k).ok());
    let (export, guard) = match telemetry::layer(endpoint)? {
        Some((layer, guard)) => (Some(layer), Some(guard)),
        None => (None, None),
    };
    let _ = tracing_subscriber::registry().with(console).with(export).try_init();
    Ok(guard)
}

struct Out {
    json: bool,
}

impl Out {
    fn emit<T: Serialize>(&self, value: &T, human: impl FnOnce() -> String) -> Result<()> {
        if self.json {
            println!("{}", serde_json::to_string_pretty(value)?);
        } else {
            let text = human();
            if !text.is_empty() {
                println!("{}", text.trim_end());
            }
        }
        Ok(())
    }
}

async fn dispatch(cli: Cli) -> Result<ExitCode> {
    let out = Out { json: cli.json };
    if let Command::Init { force } = cli.command {
        return init(force, &out).map(|()| ExitCode::SUCCESS);
    }
    if let Command::Setup { detect: true, .. } = cli.command {
        let store = secrets::Secrets::new(None, true)?;
        let found = setup::Found::from(&setup::detect(&store).await?);
        out.emit(&found, || format!("{found:#?}"))?;
        return Ok(ExitCode::SUCCESS);
    }
    if let Command::Setup { yes, .. } = cli.command {
        return setup_cmd(cli.config.as_deref(), yes, &out).await;
    }
    let loaded = config::load(cli.config.as_deref())?;
    if let Command::Secrets(cmd) = &cli.command {
        let store = secrets::Secrets::new(Some(&loaded.dotenv_path()), loaded.config.ronin.keyring)?
            .with_github_cli(loaded.config.ronin.github_cli_login);
        return secrets_cmd(&store, cmd, &out).await.map(|()| ExitCode::SUCCESS);
    }
    match &cli.command {
        Command::Status => return status_cmd(&loaded, &out).await,
        Command::Enable { part } => return part_cmd(&loaded, *part, true, &out).await,
        Command::Disable { part } => return part_cmd(&loaded, *part, false, &out).await,
        _ => {}
    }
    let app = App::build(loaded, cli.send_policy).await?;
    for note in &app.notes {
        tracing::info!("{note}");
    }
    match cli.command {
        Command::Init { .. }
        | Command::Setup { .. }
        | Command::Secrets(_)
        | Command::Status
        | Command::Enable { .. }
        | Command::Disable { .. } => unreachable!("handled above"),
        Command::Config(ConfigCmd::Check) => config_check(&app, &out).await,
        Command::Config(ConfigCmd::Show) => config_show(&app, &out).map(|()| ExitCode::SUCCESS),
        Command::Tasks(cmd) => tasks_cmd(&app, cmd, &out).await.map(|()| ExitCode::SUCCESS),
        Command::Run(args) => run_cmd(&app, args, &out).await,
        Command::Runs(cmd) => runs_cmd(&app, cmd, &out).await.map(|()| ExitCode::SUCCESS),
        Command::Drafts(cmd) => drafts_cmd(&app, cmd, &out).await.map(|()| ExitCode::SUCCESS),
        Command::Pr(PrCmd::MarkReady { pr, actor }) => mark_ready(&app, &pr, actor.as_deref(), &out)
            .await
            .map(|()| ExitCode::SUCCESS),
        Command::Pr(PrCmd::Sync) => pr_sync(&app, &out).await,
        Command::Serve {
            api,
            bind,
            no_scheduler,
            exit_with_stdin,
        } => serve(&app, api, bind, no_scheduler, exit_with_stdin)
            .await
            .map(|()| ExitCode::SUCCESS),
        Command::Tui { actor } => {
            if !std::io::stdout().is_terminal() || !std::io::stdin().is_terminal() {
                return Err(RoninError::invalid_input(
                    "`ronin tui` needs an interactive terminal; use `ronin drafts` and `ronin runs` in scripts",
                ));
            }
            let config = ronin_tui::TuiConfig {
                actor: app.actor(actor.as_deref())?,
                ..ronin_tui::TuiConfig::default()
            };
            ronin_tui::run(app.scheduler.clone(), config)
                .await
                .map(|()| ExitCode::SUCCESS)
        }
        Command::Audit(cmd) => audit_cmd(&app, cmd, &out).await,
        Command::Triggers(cmd) => triggers_cmd(&app, cmd, &out).await,
        Command::Autopilot(cmd) => autopilot_cmd(&app, cmd, &out).await,
        Command::Sleep { until, stop_current } => sleep_cmd(&app, until, stop_current, &out).await,
        Command::Wake => {
            let who = app.actor(None)?;
            let status = app.scheduler.sleep().wake(&app.scheduler, &who).await?;
            out.emit(&status, || {
                "Ronin is awake: queued and planned tasks start again.\n".to_string()
            })?;
            Ok(ExitCode::SUCCESS)
        }
        Command::Mcp { read_only } => mcp(&app, read_only).await.map(|()| ExitCode::SUCCESS),
    }
}

// ---- init, config, secrets ---------------------------------------------------------------------

fn init(force: bool, out: &Out) -> Result<()> {
    let path = std::env::current_dir()?.join(config::DEFAULT_FILE);
    if path.exists() && !force {
        return Err(RoninError::invalid_input(format!(
            "`{}` exists; pass --force to overwrite it",
            path.display()
        )));
    }
    std::fs::write(&path, config::TEMPLATE)?;
    let data = std::env::current_dir()?.join(".ronin");
    std::fs::create_dir_all(&data)?;
    out.emit(&json!({ "config": path, "data_dir": data }), || {
        format!(
            "Wrote {}\nCreated {}\n\nNext:\n  1. Edit config.toml: [llm.openai], a tracker ([trackers.jira|azure_devops|github|linear]), [scm.github], [comm.slack].\n  \
             2. ronin secrets set openai_api_key   (and your tracker's token, github_token, slack_bot_token)\n  \
             3. ronin config check\n  4. ronin tasks pull && ronin run PROJ-1 --mode development --wait\n\n\
             Add .ronin/ and .env to .gitignore. For a guided start, `ronin setup` asks a few questions instead.",
            path.display(),
            data.display()
        )
    })
}

/// `ronin setup`: interview, write, store secrets, then offer the connection check.
async fn setup_cmd(target: Option<&std::path::Path>, yes: bool, out: &Out) -> Result<ExitCode> {
    let store = secrets::Secrets::new(None, true)?;
    eprintln!("Looking at this folder and computer…");
    let detected = setup::detect(&store).await?;
    let mut prompt = setup::Terminal::new();
    let mut machine = setup::System::new(detected.package_manager);
    let plan = match setup::interview(&mut prompt, &mut machine, &detected, target, yes) {
        Err(e) if setup::is_quit(&e) => {
            eprintln!("Quit. Nothing was written; run `ronin setup` again any time.");
            return Ok(ExitCode::FAILURE);
        }
        plan => plan?,
    };
    let next = plan.next.clone();
    let applied = setup::apply(plan, &store, &mut machine).await?;
    let config_arg = if Some(&applied.config) == detected.user_config.as_ref() {
        String::new()
    } else {
        format!(" --config {}", applied.config.display())
    };
    out.emit(&applied, || {
        let mut text = format!("\nWrote {}\nData in {}\n", applied.config.display(), applied.data_dir.display());
        if !applied.stored.is_empty() {
            text.push_str(&format!("Stored in the OS keyring: {}\n", applied.stored.join(", ")));
        }
        for (name, why) in &applied.not_stored {
            text.push_str(&format!(
                "Could not store {name} ({why}). Set RONIN_{} in the environment or a .env file next to the config.\n",
                name.to_ascii_uppercase()
            ));
        }
        if let Some(file) = &applied.gitignore {
            text.push_str(&format!("Ignored .ronin/ and .env in {}\n", file.display()));
        }
        match &applied.mcp {
            Some(Ok(())) => text.push_str("Added Ronin to Claude Code: ask Claude for your tickets, or to run Ronin on one.\n"),
            Some(Err(why)) => text.push_str(&format!(
                "Could not add Ronin to Claude Code ({why}). Later: claude mcp add ronin -- ronin{config_arg} mcp\n"
            )),
            None => {}
        }
        if !applied.missing.is_empty() {
            text.push_str("\nStill to set:\n");
            for name in &applied.missing {
                text.push_str(&format!("  ronin{config_arg} secrets set {name}\n"));
            }
        }
        text.push_str("\nNext:\n");
        for line in &next {
            text.push_str(&format!("  {line}\n"));
        }
        text.push_str(&format!(
            "  ronin{config_arg} tasks pull         # your tickets\n  ronin{config_arg} run KEY --mode development --wait\n"
        ));
        text
    })?;
    if out.json || !(yes || setup::confirm_check(&mut prompt)?) {
        return Ok(ExitCode::SUCCESS);
    }
    let loaded = config::load(Some(&applied.config))?;
    let app = App::build(loaded, None).await?;
    config_check(&app, out).await
}

fn loaded_secrets(loaded: &config::Loaded) -> Result<secrets::Secrets> {
    Ok(
        secrets::Secrets::new(Some(&loaded.dotenv_path()), loaded.config.ronin.keyring)?
            .with_github_cli(loaded.config.ronin.github_cli_login),
    )
}

/// Is Ronin added to Claude Code? `None` when Claude Code is not installed.
fn mcp_registered() -> Option<bool> {
    logins::on_path("claude").then(|| {
        std::process::Command::new(logins::program("claude"))
            .args(["mcp", "get", "ronin"])
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .is_ok_and(|s| s.success())
    })
}

async fn status_cmd(loaded: &config::Loaded, out: &Out) -> Result<ExitCode> {
    let store = loaded_secrets(loaded)?;
    let status = parts::status(loaded, &store, mcp_registered(), logins::on_path).await?;
    out.emit(&status, || parts::render_status(&status))?;
    Ok(ExitCode::SUCCESS)
}

/// Adds Ronin to Claude Code, or removes it.
fn mcp_switch(path: &std::path::Path, on: bool) -> Result<parts::Change> {
    let Some(registered) = mcp_registered() else {
        return Err(RoninError::invalid_input(
            "Claude Code is not installed (no `claude` on PATH)",
        ));
    };
    let mut change = parts::Change {
        part: parts::Part::Mcp,
        on,
        changed: registered != on,
        notes: Vec::new(),
    };
    if !change.changed {
        return Ok(change);
    }
    let args: Vec<String> = if on {
        let user = setup::user_config_file(|k| std::env::var(k).ok());
        let config_args = if user.as_deref() == Some(path) {
            Vec::new()
        } else {
            vec!["--config".to_string(), path.display().to_string()]
        };
        let exe = std::env::current_exe().unwrap_or_else(|_| "ronin".into());
        setup::mcp_add_args(&exe, &config_args)
    } else {
        ["mcp", "remove", "--scope", "user", "ronin"].map(String::from).to_vec()
    };
    let output = std::process::Command::new(logins::program("claude"))
        .args(&args)
        .stdin(std::process::Stdio::null())
        .output()?;
    if !output.status.success() {
        let text = String::from_utf8_lossy(&output.stderr);
        let why = text.lines().map(str::trim).find(|l| !l.is_empty()).unwrap_or("failed");
        return Err(RoninError::Other(format!("claude {}: {why}", args[..2].join(" "))));
    }
    if on {
        change
            .notes
            .push("Ask Claude Code for your tickets, or to run Ronin on one.".into());
    }
    Ok(change)
}

async fn part_cmd(loaded: &config::Loaded, part: parts::Part, on: bool, out: &Out) -> Result<ExitCode> {
    let Some(path) = loaded.path.clone() else {
        return Err(RoninError::invalid_input("no config yet: run `ronin setup` first"));
    };
    let change = if part == parts::Part::Mcp {
        mcp_switch(&path, on)?
    } else {
        let text = std::fs::read_to_string(&path)?;
        let (new, mut change) = parts::edit(&text, &loaded.config, part, on)?;
        if change.changed {
            parts::write(&path, &new)?;
        }
        if on {
            let reloaded = config::load(Some(&path))?;
            let store = loaded_secrets(&reloaded)?;
            if let Some(name) = part.secret()
                && store.lookup(name).await?.is_none()
            {
                change.notes.push(format!("It needs a key: ronin secrets set {name}"));
            }
            if let Some(engine) = part.engine() {
                let program = if engine == "claude_code" { "claude" } else { engine };
                if !logins::on_path(program) {
                    change
                        .notes
                        .push(format!("`{program}` is not on PATH; install it before the next run."));
                }
            }
            if part == parts::Part::GhLogin && logins::github_cli_token().await.is_none() {
                change
                    .notes
                    .push("The GitHub CLI is not signed in here: run `gh auth login`.".into());
            }
            if part == parts::Part::AzLogin && !logins::azure_cli_signed_in().await {
                change
                    .notes
                    .push("The Azure CLI is not signed in here: run `az login`.".into());
            }
        }
        change
    };
    out.emit(&change, || {
        let mut text = match (change.changed, on) {
            (true, true) => format!("Turned on {} ({}).", part.name(), path.display()),
            (true, false) => format!("Turned off {} ({}).", part.name(), path.display()),
            (false, true) => format!("{} is already on.", part.name()),
            (false, false) => format!("{} is already off.", part.name()),
        };
        for note in &change.notes {
            text.push_str(&format!("\n  {note}"));
        }
        text
    })?;
    Ok(ExitCode::SUCCESS)
}

async fn secrets_cmd(store: &secrets::Secrets, cmd: &SecretsCmd, out: &Out) -> Result<()> {
    match cmd {
        SecretsCmd::Set { name } => {
            secrets::check_name(name)?;
            let value = if std::io::stdin().is_terminal() {
                rpassword::prompt_password(format!("Value for {name} (input hidden): "))?
            } else {
                let mut buf = String::new();
                std::io::stdin().read_to_string(&mut buf)?;
                buf
            };
            let value = value.trim();
            if value.is_empty() {
                return Err(RoninError::invalid_input("empty value; nothing stored"));
            }
            if let Some(why) = setup::looks_wrong(name, value) {
                return Err(RoninError::invalid_input(format!(
                    "that doesn't look like a {name}: {why}; nothing stored"
                )));
            }
            store.set(name, &Secret::new(value)).await?;
            let shadowed = std::env::var_os(store.var_name(name)).is_some();
            out.emit(
                &json!({ "stored": name, "in": "os_keyring", "shadowed_by_env": shadowed }),
                || {
                    let mut text = format!("Stored {name} in the OS keyring.");
                    if shadowed {
                        text.push_str(&format!(
                            "\nNote: {} is set in the environment and takes precedence.",
                            store.var_name(name)
                        ));
                    }
                    text
                },
            )
        }
        SecretsCmd::Delete { name } => {
            store.delete(name).await?;
            out.emit(&json!({ "deleted": name }), || {
                format!("Removed {name} from the OS keyring (if it was there).")
            })
        }
        SecretsCmd::List => {
            let status = store.status().await?;
            let rows: Vec<_> = secrets::KNOWN
                .iter()
                .map(|(name, what)| {
                    let source = status.get(name).copied().flatten();
                    json!({ "name": name, "set": source.is_some(), "source": source.map(|s| s.to_string()), "env": store.var_name(name), "purpose": what })
                })
                .collect();
            out.emit(&rows, || {
                let mut text = String::new();
                for (name, what) in secrets::KNOWN {
                    let source = status.get(name).copied().flatten();
                    let state = source.map_or_else(|| "not set".to_string(), |s| format!("set ({s})"));
                    text.push_str(&format!("{name:<16} {state:<22} {what}\n"));
                }
                text
            })
        }
    }
}

fn config_show(app: &App, out: &Out) -> Result<()> {
    let c = &app.loaded.config;
    let value = json!({
        "config_file": app.loaded.path,
        "data_dir": app.loaded.data_dir(),
        "store": { "backend": format!("{:?}", c.store.backend).to_lowercase(), "path": app.loaded.store_path() },
        "memory": { "backend": format!("{:?}", c.memory.backend).to_lowercase(), "path": app.loaded.memory_path() },
        "llm": {
            "provider": c.llm.default_provider().as_str(),
            "embeddings": c.llm.embedder().map(|e| e.as_str()),
            "openai": c.llm.openai.as_ref().map(|o| json!({ "base_url": o.base_url, "model": o.model, "embedding_model": o.embedding_model })),
            "anthropic": c.llm.anthropic.as_ref().map(|a| json!({ "base_url": a.base_url, "model": a.model, "effort": a.effort, "refusal_fallback": a.refusal_fallback })),
            "modes": c.llm.modes,
        },
        "agents": {
            "claude_code": c.agents.claude_code.as_ref().map(|a| json!({ "command": a.command, "auth": a.auth, "model": a.model, "sandbox": a.sandbox, "max_turns": a.max_turns, "max_cost_usd": a.max_cost_usd })),
            "codex": c.agents.codex.as_ref().map(|a| json!({ "command": a.command, "auth": a.auth, "model": a.model, "timeout_secs": a.timeout_secs, "pricing": a.pricing })),
            "gemini": c.agents.gemini.as_ref().map(|a| json!({ "command": a.command, "auth": a.auth, "model": a.model, "sandbox": a.sandbox, "max_turns": a.max_turns, "trust_workspace": a.trust_workspace, "pricing": a.pricing })),
            "copilot": c.agents.copilot.as_ref().map(|a| json!({ "command": a.command, "auth": a.auth, "model": a.model, "timeout_secs": a.timeout_secs, "allowed_commands": a.allowed_commands, "pricing": a.pricing })),
            "aider": c.agents.aider.as_ref().map(|a| json!({ "command": a.command, "model": a.model, "keys": a.keys, "edit_format": a.edit_format, "trust_repo_config": a.trust_repo_config, "pricing": a.pricing })),
        },
        "engine": c.modes.development.engine.as_deref().unwrap_or("builtin"),
        "trackers": {
            "default": app.loaded.default_tracker(),
            "jira": c.trackers.jira.as_ref().map(|j| &j.base_url),
            "azure_devops": c.trackers.azure_devops.as_ref().map(|a| json!({ "org_url": a.org_url, "project": a.project, "auth": a.auth })),
            "github": c.trackers.github.as_ref().map(|g| json!({ "api_url": g.api_url, "repos": g.repos.len() })),
            "linear": c.trackers.linear.as_ref().map(|l| json!({ "api_url": l.api_url, "team": l.team })),
        },
        "scm": { "workspace": app.loaded.resolve(&c.scm.local.workspace), "branch_prefix": c.scm.local.branch_prefix, "github": c.scm.github.as_ref().map(|g| &g.api_url) },
        "slack": c.comm.slack.as_ref().map(|s| &s.api_url),
        "send_policy": app.services.gate.config(),
        "budget": c.budget,
        "scheduler": c.scheduler,
        "api": { "bind": c.api.bind },
        "triggers": c.triggers.github.as_ref().map(|g| json!({
            "active": app.scheduler.triggers().is_some(),
            "repos": g.repos,
            "poll_secs": c.triggers.poll_secs,
            "command": c.triggers.command,
            "labels": c.triggers.labels,
            "allowed_users": c.triggers.allowed_users,
            "allow_collaborators": c.triggers.allow_collaborators,
            "max_runs_per_hour": c.triggers.max_runs_per_hour,
            "max_cost_usd": c.triggers.max_cost_usd,
        })),
    });
    out.emit(&value, || serde_json::to_string_pretty(&value).unwrap_or_default())
}

async fn config_check(app: &App, out: &Out) -> Result<ExitCode> {
    let mut checks: Vec<(String, std::result::Result<String, String>)> = Vec::new();
    let mut push = |name: &str, result: std::result::Result<String, String>| checks.push((name.to_string(), result));

    push(
        "config",
        Ok(app.loaded.path.as_ref().map_or_else(
            || "no config.toml found; using defaults".into(),
            |p| p.display().to_string(),
        )),
    );
    let policy = app.services.gate.config();
    push(
        "send policy",
        if policy.mode == SendPolicy::Autonomous {
            Err("autonomous: drafts are sent without approval".into())
        } else {
            Ok(format!(
                "{} {}",
                policy.mode,
                if policy.allow_list.is_empty() {
                    String::new()
                } else {
                    format!(
                        "{:?}",
                        policy.allow_list.iter().map(ToString::to_string).collect::<Vec<_>>()
                    )
                }
            ))
        },
    );
    match app
        .services
        .store
        .list_runs(&RunFilter {
            limit: Some(1),
            ..RunFilter::default()
        })
        .await
    {
        Ok(_) => push(
            "store",
            Ok(format!("{:?} reachable", app.loaded.config.store.backend).to_lowercase()),
        ),
        Err(e) => push("store", Err(e.to_string())),
    }
    match app.services.store.verify_audit().await {
        Ok(n) => push("audit chain", Ok(format!("intact, {n} entries"))),
        Err(e) => push("audit chain", Err(e.to_string())),
    }
    let llm = &app.services.llm;
    let llm_config = &app.loaded.config.llm;
    let ollama = llm_config.default_provider() == config::LlmBackend::Openai
        && llm_config
            .openai
            .as_ref()
            .is_some_and(|o| setup::is_local_ollama(&o.base_url));
    push(
        "llm",
        if llm.default_model() == "unconfigured" {
            Err("not configured".into())
        } else if ollama {
            let model = llm.default_model();
            match setup::ollama_running() {
                None => Err("Ollama is not running on this computer: start the Ollama app (or `ollama serve`)".into()),
                Some(models)
                    if !models
                        .iter()
                        .any(|m| m == model || m.strip_suffix(":latest") == Some(model)) =>
                {
                    Err(format!("Ollama has no {model}: ollama pull {model}"))
                }
                Some(_) => Ok(format!("Ollama on this computer, {model} (running; no call made)")),
            }
        } else {
            Ok(format!("{} model {} (no call made)", llm.kind(), llm.default_model()))
        },
    );
    for (mode, model) in &app.loaded.config.llm.modes {
        push(&format!("llm for {mode}"), Ok(model.clone()));
    }
    if let Some(triggers) = app.scheduler.triggers() {
        let who = triggers.config().allowed_users.join(", ");
        for (name, login) in triggers.whoami().await {
            match login {
                Ok(login) => push(
                    &format!("triggers {name}"),
                    Ok(format!("token of @{login}; allowed: {who}")),
                ),
                Err(e) => push(
                    &format!("triggers {name}"),
                    Err(app.services.redactor.scrub(&e.to_string())),
                ),
            }
        }
    } else if app.loaded.config.triggers.github.is_some() {
        let why: Vec<&str> = app
            .notes
            .iter()
            .filter(|n| n.contains("triggers"))
            .map(String::as_str)
            .collect();
        push(
            "triggers github",
            Err(if why.is_empty() {
                "not active".to_string()
            } else {
                why.join("; ")
            }),
        );
    }
    for agent in app.services.agents() {
        let name = format!("agent {}", agent.name());
        match agent.health().await {
            Ok(version) => push(&name, Ok(version)),
            Err(e) => push(&name, Err(app.services.redactor.scrub(&e.to_string()))),
        }
    }
    let engine = app
        .loaded
        .config
        .modes
        .development
        .engine
        .as_deref()
        .unwrap_or("builtin");
    push(
        "engine",
        if engine == "builtin" || app.services.agent(engine).is_ok() {
            Ok(format!("{engine} (development, bug_fix, tester, docs)"))
        } else {
            Err(format!("{engine} is not configured: add [agents.{engine}]"))
        },
    );
    let mut trackers = 0;
    for tracker in app.services.trackers() {
        trackers += 1;
        let name = format!("tracker {}", tracker.kind());
        match tracker.health().await {
            Ok(()) => push(&name, Ok("reachable, token accepted".into())),
            Err(e) => push(&name, Err(app.services.redactor.scrub(&e.to_string()))),
        }
    }
    if trackers == 0 {
        push("trackers", Err("none configured".into()));
    }
    for kind in [ScmKind::LocalGit, ScmKind::GitHub] {
        if app.services.scm(kind).is_ok() {
            push(&format!("scm {kind}"), Ok("configured".into()));
        }
    }
    match tokio::process::Command::new(&app.loaded.config.scm.local.program)
        .arg("--version")
        .output()
        .await
    {
        Ok(o) if o.status.success() => push("git", Ok(String::from_utf8_lossy(&o.stdout).trim().to_string())),
        Ok(o) => push("git", Err(String::from_utf8_lossy(&o.stderr).trim().to_string())),
        Err(e) => push("git", Err(format!("`{}`: {e}", app.loaded.config.scm.local.program))),
    }
    for kind in ronin_core::draft::ChannelKind::ALL {
        if app.services.channel(*kind).is_some() {
            push(
                &format!("channel {kind}"),
                Ok("configured (drafts only until approved)".into()),
            );
        }
    }
    let status = app.secrets.status().await?;
    let set: Vec<&str> = status.iter().filter(|(_, s)| s.is_some()).map(|(n, _)| *n).collect();
    push(
        "secrets",
        Ok(if set.is_empty() {
            "none set".into()
        } else {
            set.join(", ")
        }),
    );

    // A key the service refused: say which one, where it came from, and how to replace it.
    let mut fixes: Vec<String> = Vec::new();
    for (name, r) in &checks {
        let Err(detail) = r else { continue };
        if !detail.contains("401") {
            continue;
        }
        let secret = match name.as_str() {
            n if n.ends_with(" github") => "github_token",
            "tracker jira" => "jira_token",
            "tracker azure_devops" => "azure_devops_pat",
            "tracker linear" => "linear_api_key",
            _ => continue,
        };
        let from = status
            .get(secret)
            .and_then(|s| s.as_ref())
            .map(|s| format!(" (from {s})"))
            .unwrap_or_default();
        let mut fix = format!("{name}: {secret}{from} was refused. Replace it: ronin secrets set {secret}");
        if secret == "github_token" {
            fix.push_str(
                ". Or remove it (ronin secrets delete github_token) and run `ronin setup` to sign in with your browser instead",
            );
        }
        if !fixes.iter().any(|f| f.contains(&format!(": {secret}"))) {
            fixes.push(fix);
        }
    }

    let failed = checks.iter().filter(|(_, r)| r.is_err()).count();
    let value: Vec<_> = checks
        .iter()
        .map(|(name, r)| match r {
            Ok(detail) => json!({ "check": name, "ok": true, "detail": detail }),
            Err(detail) => json!({ "check": name, "ok": false, "detail": detail }),
        })
        .collect();
    out.emit(
        &json!({ "checks": value, "notes": app.notes, "fixes": fixes, "failed": failed }),
        || {
            let mut text = String::new();
            for (name, r) in &checks {
                match r {
                    Ok(detail) => text.push_str(&format!("  ok    {name:<18} {detail}\n")),
                    Err(detail) => text.push_str(&format!("  FAIL  {name:<18} {detail}\n")),
                }
            }
            for note in &app.notes {
                text.push_str(&format!("  note  {note}\n"));
            }
            for fix in &fixes {
                text.push_str(&format!("  fix   {fix}\n"));
            }
            text.push_str(&format!("\n{failed} problem(s)."));
            text
        },
    )?;
    Ok(if failed == 0 {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    })
}

// ---- tasks -------------------------------------------------------------------------------------

async fn tasks_cmd(app: &App, cmd: TasksCmd, out: &Out) -> Result<()> {
    let store = &app.services.store;
    match cmd {
        TasksCmd::Pull {
            tracker,
            project,
            query,
            assignee,
            statuses,
            labels,
            limit,
        } => {
            let kind = tracker.unwrap_or_else(|| app.loaded.default_tracker());
            let client = app.services.tracker(kind)?;
            let query = TaskQuery {
                project,
                raw: query,
                assignee,
                statuses,
                labels,
                limit,
                ..TaskQuery::default()
            };
            let pulled = client.pull(&query).await?;
            let mut stored = Vec::with_capacity(pulled.len());
            for mut task in pulled {
                task.id = store.upsert_task(&task).await?;
                stored.push(task);
            }
            let entry = AuditEntry::new(Actor::System, AuditAction::TaskPulled, kind.to_string()).with_details(
                json!({ "count": stored.len(), "keys": stored.iter().map(|t| t.key()).collect::<Vec<_>>() }),
            );
            store.append(entry).await?;
            out.emit(&stored, || {
                let mut text = format!("Pulled {} task(s) from {kind}.\n", stored.len());
                text.push_str(&task_table(&stored));
                text
            })
        }
        TasksCmd::List { limit } => {
            let tasks = store
                .list_tasks(&TaskFilter {
                    limit: Some(limit),
                    ..TaskFilter::default()
                })
                .await?;
            out.emit(&tasks, || {
                if tasks.is_empty() {
                    "No tasks yet: `ronin tasks pull`.".into()
                } else {
                    task_table(&tasks)
                }
            })
        }
        TasksCmd::Timeline { key } => {
            let task = ronin_core::timeline::find_task(&**store, &key).await?;
            let timeline = ronin_core::timeline::task_timeline(&**store, &task).await?;
            out.emit(&timeline, || timeline_view::render_timeline(&timeline))
        }
        TasksCmd::History {
            query,
            outcome,
            mode,
            since,
            all,
            limit,
        } => {
            let query = ronin_core::timeline::HistoryQuery {
                text: query,
                outcome,
                mode,
                since: since.as_deref().map(timeline_view::parse_since).transpose()?,
                include_idle: all,
                limit: Some(limit),
            };
            let rows = ronin_core::timeline::history(&**store, &query).await?;
            out.emit(&rows, || timeline_view::render_history(&rows))
        }
        TasksCmd::Show { key, tracker, refresh } => {
            let kind = tracker.unwrap_or_else(|| app.loaded.default_tracker());
            let task = resolve_task(&app.services, kind, &key, refresh).await?;
            out.emit(&task, || {
                let mut text = format!(
                    "{} — {}\n{} · {} · priority {} · repo {}\n",
                    task.key(),
                    task.title,
                    task.kind,
                    task.status,
                    task.priority,
                    task.repo.as_ref().map_or_else(
                        || format!("(none: map one in [trackers.{}.repos])", task.external.tracker),
                        ToString::to_string
                    )
                );
                if let Some(url) = &task.external.url {
                    text.push_str(&format!("{url}\n"));
                }
                text.push('\n');
                text.push_str(task.description.trim());
                if !task.acceptance_criteria.is_empty() {
                    text.push_str("\n\nAcceptance criteria:\n");
                    for ac in &task.acceptance_criteria {
                        text.push_str(&format!("  - {ac}\n"));
                    }
                }
                text
            })
        }
    }
}

fn task_table(tasks: &[ronin_core::task::Task]) -> String {
    let mut text = String::new();
    for t in tasks {
        let repo = t.repo.as_ref().map_or_else(|| "-".to_string(), ToString::to_string);
        text.push_str(&format!(
            "{:<12} {:<12} {:<24} {}\n",
            t.key(),
            t.status.to_string(),
            clip(&repo, 24),
            clip(&t.title, 70)
        ));
    }
    text
}

fn clip(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        text.to_string()
    } else {
        let mut s: String = text.chars().take(max.saturating_sub(1)).collect();
        s.push('…');
        s
    }
}

// ---- autopilot ---------------------------------------------------------------------------------

/// `--every`: `15m`, `1h`, `90m`, `2h30m` or bare minutes.
fn minutes(text: &str) -> Result<u32> {
    let t = text.trim().to_lowercase();
    let bad = || RoninError::invalid_input(format!("--every `{text}`: use 15m, 30m, 1h or 2h"));
    if let Ok(m) = t.parse::<u32>() {
        return Ok(m);
    }
    let (hours, rest) = match t.split_once('h') {
        Some((h, rest)) => (h.trim().parse::<u32>().map_err(|_| bad())?, rest),
        None => (0, t.as_str()),
    };
    let mins = match rest.trim().trim_end_matches("min").trim_end_matches('m') {
        "" => 0,
        m => m.trim().parse::<u32>().map_err(|_| bad())?,
    };
    Ok(hours * 60 + mins)
}

fn autopilot_text(s: &ronin_scheduler::AutopilotStatus) -> String {
    let local = |t: chrono::DateTime<chrono::Utc>| t.with_timezone(&chrono::Local).format("%a %d %b %H:%M").to_string();
    let mut text = format!("{}\n", s.doing);
    if s.on {
        let set = &s.settings;
        text.push_str(&format!(
            "On since {} by {}; checks every {} min and after each task; works {}; until {}.\n",
            s.since.map(local).unwrap_or_default(),
            s.by.as_deref().unwrap_or("?"),
            set.every_mins,
            set.hours_text(),
            set.until.map_or_else(|| "turned off".to_string(), local)
        ));
        text.push_str(&format!(
            "Today: {} of {} tasks, ${:.2} of ${:.2}.\n",
            s.today_tasks, set.max_tasks_per_day, s.today_cost_usd, set.max_cost_per_day_usd
        ));
    }
    let r = &s.report;
    if r.since.is_some() {
        text.push_str(&format!(
            "Since {}: {} done, {} stopped, {} skipped, ${:.2}.\n",
            r.since.map(local).unwrap_or_default(),
            r.done.len(),
            r.stopped.len(),
            r.skipped.len(),
            r.cost_usd
        ));
        for i in &r.done {
            text.push_str(&format!(
                "  done     {} {}{}\n",
                i.task_key,
                i.title,
                i.pr_url.as_deref().map(|u| format!("  {u}")).unwrap_or_default()
            ));
        }
        for i in &r.stopped {
            text.push_str(&format!("  stopped  {} {} ({})\n", i.task_key, i.title, i.state));
        }
        for k in &r.skipped {
            text.push_str(&format!("  skipped  {}: {}\n", k.task_key, k.why));
        }
    }
    text
}

async fn autopilot_cmd(app: &App, cmd: AutopilotCmd, out: &Out) -> Result<ExitCode> {
    let scheduler = &app.scheduler;
    let autopilot = scheduler.autopilot();
    let status = match cmd {
        AutopilotCmd::Status => autopilot.status(scheduler).await?,
        AutopilotCmd::Off { stop_current } => {
            let who = app.actor(None)?;
            autopilot.turn_off(scheduler, &who, stop_current).await?
        }
        AutopilotCmd::On {
            every,
            until,
            max_tasks,
            max_cost,
            max_tries,
            only_label,
            assignee,
            tracker,
            hours,
            weekdays,
            every_day,
        } => {
            let who = app.actor(None)?;
            let current = autopilot.status(scheduler).await?.settings;
            let hours = match hours.as_deref() {
                Some(text) => ronin_scheduler::WorkHours::parse(text)?,
                None => current.hours.clone(),
            };
            let weekdays_only = if weekdays {
                true
            } else if every_day {
                false
            } else {
                current.weekdays_only
            };
            let settings = ronin_scheduler::AutopilotSettings {
                every_mins: every.as_deref().map(minutes).transpose()?.unwrap_or(current.every_mins),
                until: until
                    .as_deref()
                    .map(|t| start_time(t, chrono::Local::now()))
                    .transpose()?,
                max_tasks_per_day: max_tasks.unwrap_or(current.max_tasks_per_day),
                max_cost_per_day_usd: max_cost.unwrap_or(current.max_cost_per_day_usd),
                max_tries: max_tries.unwrap_or(current.max_tries),
                only_label: only_label.or(current.only_label).filter(|l| !l.trim().is_empty()),
                assignee: Some(assignee.or(current.assignee).unwrap_or_else(|| who.clone())),
                tracker: tracker.or(current.tracker).or(Some(app.loaded.default_tracker())),
                hours,
                weekdays_only,
                ..current
            };
            let status = autopilot.turn_on(scheduler, settings, &who).await?;
            if !out.json {
                eprintln!("Autopilot works inside `ronin serve` (or Ronin Desktop): start one if neither is running.");
            }
            status
        }
    };
    out.emit(&status, || autopilot_text(&status))?;
    Ok(ExitCode::SUCCESS)
}

async fn sleep_cmd(app: &App, until: Option<String>, stop_current: bool, out: &Out) -> Result<ExitCode> {
    let who = app.actor(None)?;
    let until = until
        .as_deref()
        .map(|t| start_time(t, chrono::Local::now()))
        .transpose()?;
    let status = app
        .scheduler
        .sleep()
        .sleep(&app.scheduler, until, &who, stop_current)
        .await?;
    out.emit(&status, || {
        let wake = status.until.map_or_else(
            || "until woken (`ronin wake`)".to_string(),
            |u| format!("until {}", u.with_timezone(&chrono::Local).format("%a %d %b %H:%M")),
        );
        format!(
            "Ronin is asleep {wake}. Nothing starts until then; queued and planned tasks wait, and so does Autopilot.\n{}",
            if stop_current {
                "The task it was working on goes back to the queue and carries on after waking.\n"
            } else {
                "A task it is working on now finishes first.\n"
            }
        )
    })?;
    Ok(ExitCode::SUCCESS)
}

// ---- runs --------------------------------------------------------------------------------------

/// `--at`: `HH:MM` (the next time the clock shows it), `YYYY-MM-DD HH:MM` in local time, or
/// RFC 3339.
fn start_time(text: &str, now: chrono::DateTime<chrono::Local>) -> Result<chrono::DateTime<chrono::Utc>> {
    use chrono::{Local, NaiveDateTime, NaiveTime, TimeZone};
    let text = text.trim();
    let bad = || RoninError::invalid_input(format!("--at `{text}`: use 15:00, 2026-12-24 09:30 or RFC 3339"));
    if let Ok(at) = chrono::DateTime::parse_from_rfc3339(text) {
        return Ok(at.with_timezone(&chrono::Utc));
    }
    let local = |naive: NaiveDateTime| {
        Local
            .from_local_datetime(&naive)
            .earliest()
            .map(|at| at.with_timezone(&chrono::Utc))
            .ok_or_else(bad)
    };
    if let Ok(time) = NaiveTime::parse_from_str(text, "%H:%M") {
        let today = now.date_naive().and_time(time);
        let at = local(today)?;
        return if at > now.with_timezone(&chrono::Utc) {
            Ok(at)
        } else {
            local(today + chrono::Duration::days(1))
        };
    }
    NaiveDateTime::parse_from_str(text, "%Y-%m-%d %H:%M")
        .map_err(|_| bad())
        .and_then(local)
}

async fn run_cmd(app: &App, args: RunArgs, out: &Out) -> Result<ExitCode> {
    let tracker = args.tracker.unwrap_or_else(|| app.loaded.default_tracker());
    let task = resolve_task(&app.services, tracker, &args.key, args.refresh).await?;
    let mut request = RunRequest::new(args.mode);
    request.budget = app.loaded.config.budget.clone();
    if let Some(usd) = args.budget_usd {
        if !(usd.is_finite() && usd > 0.0) {
            return Err(RoninError::invalid_input("--budget-usd must be a positive number"));
        }
        request.budget.max_cost = Some(Usd::from_dollars(usd));
    }
    if let Some(calls) = args.max_calls {
        request.budget.max_llm_calls = Some(calls);
    }
    request.dry_run = args.dry_run;
    request.ask = args.ask.filter(|a| !a.trim().is_empty());
    request.reply_to = args.reply_to;
    request.start_at = args
        .at
        .as_deref()
        .map(|at| start_time(at, chrono::Local::now()))
        .transpose()?;
    if args.allow_sensitive {
        let who = app.actor(args.actor.as_deref())?;
        request.allow_sensitive = Some(Approval::human(
            who,
            Some("--allow-sensitive on the command line".into()),
        ));
    }
    let run = app.scheduler.enqueue(&task, request).await?;
    if !args.wait {
        out.emit(&run, || {
            let when = run.start_at.map_or_else(String::new, |at| {
                format!(", to start at {}", at.with_timezone(&chrono::Local).format("%a %d %b %H:%M"))
            });
            format!(
                "Queued run {} ({} for {}, lane {}{when}).\n`ronin serve` will pick it up; follow it with `ronin runs show {}`.",
                run.id, run.mode, run.task_key, run.lane, run.id
            )
        })?;
        return Ok(ExitCode::SUCCESS);
    }
    if !out.json {
        eprintln!(
            "Running {} ({} for {}) here. Ctrl-C leaves it resumable.",
            run.id, run.mode, run.task_key
        );
    }
    let id = run.id;
    let work = async {
        loop {
            let report = app.scheduler.run_now(id).await?;
            if report.run.state != RunState::Queued {
                return Ok::<_, RoninError>(report);
            }
            let wait = app.scheduler.backoff_remaining(id).unwrap_or(Duration::ZERO) + Duration::from_millis(200);
            if !out.json {
                eprintln!(
                    "Transient failure; retrying in {}s (attempt {}).",
                    wait.as_secs(),
                    report.run.attempt
                );
            }
            tokio::time::sleep(wait).await;
        }
    };
    let report = tokio::select! {
        report = work => report?,
        _ = tokio::signal::ctrl_c() => {
            eprintln!("\nInterrupted. Run {id} stays resumable: `ronin serve` resumes it.");
            return Ok(ExitCode::from(130));
        }
    };
    let run = report.run;
    out.emit(
        &json!({ "run": run, "card": report.card, "escalation": report.escalation, "terminator": report.terminator }),
        || {
            run.summary
                .clone()
                .or_else(|| run.error.clone())
                .unwrap_or_else(|| format!("Run {} is {}.", run.id, run.state))
        },
    )?;
    Ok(exit_for(run.state))
}

fn exit_for(state: RunState) -> ExitCode {
    match state {
        RunState::Completed => ExitCode::SUCCESS,
        RunState::Blocked | RunState::Paused => ExitCode::from(3),
        RunState::Failed => ExitCode::from(4),
        RunState::Cancelled => ExitCode::from(5),
        _ => ExitCode::SUCCESS,
    }
}

/// A run by full id or any unique fragment of it.
async fn find_run(app: &App, query: &str) -> Result<Run> {
    if let Ok(id) = query.parse::<RunId>() {
        return app.services.store.get_run(id).await;
    }
    let needle = query.trim().trim_start_matches("run_").to_ascii_lowercase();
    if needle.len() < 4 {
        return Err(RoninError::invalid_input("give at least 4 characters of the run id"));
    }
    let mut hits: Vec<Run> = app
        .services
        .store
        .list_runs(&RunFilter::default())
        .await?
        .into_iter()
        .filter(|r| r.id.to_string().contains(&needle))
        .collect();
    match hits.len() {
        0 => Err(RoninError::not_found("run", query)),
        1 => Ok(hits.remove(0)),
        n => Err(RoninError::invalid_input(format!(
            "`{query}` matches {n} runs; give more of the id"
        ))),
    }
}

async fn find_draft(app: &App, query: &str) -> Result<Draft> {
    if let Ok(id) = query.parse::<DraftId>() {
        return app.services.store.get_draft(id).await;
    }
    let needle = query.trim().trim_start_matches("draft_").to_ascii_lowercase();
    if needle.len() < 4 {
        return Err(RoninError::invalid_input("give at least 4 characters of the draft id"));
    }
    let mut hits: Vec<Draft> = app
        .services
        .store
        .list_drafts(&DraftFilter::default())
        .await?
        .into_iter()
        .filter(|d| d.id.to_string().contains(&needle))
        .collect();
    match hits.len() {
        0 => Err(RoninError::not_found("draft", query)),
        1 => Ok(hits.remove(0)),
        n => Err(RoninError::invalid_input(format!(
            "`{query}` matches {n} drafts; give more of the id"
        ))),
    }
}

fn run_line(r: &Run) -> String {
    format!(
        "{}  {:<12} {:<16} {:<10} ${:<8.4} {}",
        r.id,
        clip(&r.task_key, 12),
        format!("{}{}", r.mode, if r.dry_run { "*" } else { "" }),
        r.state.to_string(),
        r.usage.cost.dollars(),
        r.updated_at.format("%Y-%m-%d %H:%M:%S")
    )
}

async fn runs_cmd(app: &App, cmd: RunsCmd, out: &Out) -> Result<()> {
    let store = &app.services.store;
    match cmd {
        RunsCmd::List { states, task, limit } => {
            let mut runs = store
                .list_runs(&RunFilter {
                    states,
                    ..RunFilter::default()
                })
                .await?;
            if let Some(task) = task {
                runs.retain(|r| r.task_key.eq_ignore_ascii_case(&task));
            }
            runs.reverse();
            runs.truncate(limit);
            out.emit(&runs, || {
                if runs.is_empty() {
                    return "No runs.".into();
                }
                let mut text: String = runs.iter().map(|r| run_line(r) + "\n").collect();
                if runs.iter().any(|r| r.dry_run) {
                    text.push_str("* dry run\n");
                }
                text
            })
        }
        RunsCmd::Show { id } => {
            let run = find_run(app, &id).await?;
            let steps = store.list_steps(run.id).await?;
            let artifacts = store
                .list_artifacts(&ArtifactFilter {
                    run_id: Some(run.id),
                    ..ArtifactFilter::default()
                })
                .await?;
            let drafts = store
                .list_drafts(&DraftFilter {
                    run_id: Some(run.id),
                    ..DraftFilter::default()
                })
                .await?;
            let value = json!({ "run": run, "steps": steps, "artifacts": artifacts, "drafts": drafts });
            out.emit(&value, || {
                let mut text = format!(
                    "{}\n{} · {} · {} · attempt {} · lane {}{}\nusage: {} tokens, {} LLM calls, {} steps, ${:.4}\n",
                    run.id,
                    run.task_key,
                    run.mode,
                    run.state,
                    run.attempt,
                    run.lane,
                    if run.dry_run { " · dry run" } else { "" },
                    run.usage.prompt_tokens + run.usage.completion_tokens,
                    run.usage.llm_calls,
                    run.usage.steps,
                    run.usage.cost.dollars()
                );
                if let Some(summary) = run.summary.as_deref().or(run.error.as_deref()) {
                    text.push('\n');
                    text.push_str(summary.trim_end());
                    text.push('\n');
                }
                if !steps.is_empty() {
                    text.push_str("\nSteps:\n");
                    for s in &steps {
                        text.push_str(&format!("  {:>2}. {:<28} {}", s.index, s.name, s.status));
                        if let Some(e) = &s.error {
                            text.push_str(&format!(" — {}", clip(e, 100)));
                        }
                        text.push('\n');
                    }
                }
                if !artifacts.is_empty() {
                    text.push_str("\nArtifacts:\n");
                    for a in &artifacts {
                        let link = match &a.content {
                            ronin_core::artifact::ArtifactContent::Link { url } => format!(" {url}"),
                            _ => String::new(),
                        };
                        text.push_str(&format!("  {:<16} {}{link}\n", a.kind.to_string(), a.name));
                    }
                }
                if !drafts.is_empty() {
                    text.push_str("\nDrafts:\n");
                    for d in &drafts {
                        text.push_str(&format!(
                            "  {}  {:<9} {}:{}\n",
                            d.id,
                            d.status.to_string(),
                            d.target.channel,
                            d.target.address
                        ));
                    }
                }
                text
            })
        }
        RunsCmd::Cancel { id } => {
            let run = find_run(app, &id).await?;
            let state = app.scheduler.cancel(run.id).await?;
            out.emit(&json!({ "id": run.id, "state": state }), || {
                format!("Run {} is now {state}.", run.id)
            })
        }
        RunsCmd::Requeue { id, reason } => {
            let run = find_run(app, &id).await?;
            let run = app.scheduler.requeue(run.id, &reason).await?;
            out.emit(&run, || {
                format!("Run {} is queued again; finished steps will replay.", run.id)
            })
        }
    }
}

// ---- drafts ------------------------------------------------------------------------------------

async fn drafts_cmd(app: &App, cmd: DraftsCmd, out: &Out) -> Result<()> {
    let services = &app.services;
    match cmd {
        DraftsCmd::List { all, limit } => {
            let statuses = if all {
                Vec::new()
            } else {
                vec![DraftStatus::Pending, DraftStatus::Approved, DraftStatus::Failed]
            };
            let drafts = services
                .store
                .list_drafts(&DraftFilter {
                    statuses,
                    limit: Some(limit),
                    ..DraftFilter::default()
                })
                .await?;
            out.emit(&drafts, || {
                if drafts.is_empty() {
                    return "No drafts waiting.".into();
                }
                drafts
                    .iter()
                    .map(|d| {
                        let headline = d
                            .subject
                            .clone()
                            .unwrap_or_else(|| d.body.lines().next().unwrap_or("").to_string());
                        format!(
                            "{}  {:<9} {:<28} {}\n",
                            d.id,
                            d.status.to_string(),
                            clip(&format!("{}:{}", d.target.channel, d.target.address), 28),
                            clip(&headline, 60)
                        )
                    })
                    .collect()
            })
        }
        DraftsCmd::Show { id } => {
            let d = find_draft(app, &id).await?;
            out.emit(&d, || {
                let mut text = format!(
                    "{}\nto {}:{} · {}\n",
                    d.id, d.target.channel, d.target.address, d.status
                );
                if let Some(a) = &d.approval {
                    text.push_str(&format!(
                        "approved by {} at {}\n",
                        a.principal,
                        a.at.format("%Y-%m-%d %H:%M:%S")
                    ));
                }
                if let Some(r) = &d.receipt {
                    text.push_str(&format!(
                        "sent: {}\n",
                        r.url.clone().unwrap_or_else(|| r.external_id.clone())
                    ));
                }
                if let Some(e) = &d.error {
                    text.push_str(&format!("last error: {e}\n"));
                }
                text.push('\n');
                if let Some(subject) = &d.subject {
                    text.push_str(&format!("{subject}\n\n"));
                }
                text.push_str(&d.body);
                text
            })
        }
        DraftsCmd::Approve { id, note, send, actor } => {
            let who = app.actor(actor.as_deref())?;
            let d = find_draft(app, &id).await?;
            let approved = services.approve_draft(d.id, Approval::human(who.clone(), note)).await?;
            if !send {
                return out.emit(&approved, || {
                    format!(
                        "Approved {} as {who}. Send it with `ronin drafts send {}`.",
                        approved.id, approved.id
                    )
                });
            }
            let sent = services.send_draft(d.id, Actor::Human { id: who }).await?;
            out.emit(&sent, || sent_line(&sent))
        }
        DraftsCmd::Reject { id, note, actor } => {
            let who = app.actor(actor.as_deref())?;
            let d = find_draft(app, &id).await?;
            let rejected = services.reject_draft(d.id, &who, note).await?;
            out.emit(&rejected, || format!("Rejected {} as {who}.", rejected.id))
        }
        DraftsCmd::Send { id, actor } => {
            let who = app.actor(actor.as_deref())?;
            let d = find_draft(app, &id).await?;
            let sent = services.send_draft(d.id, Actor::Human { id: who }).await?;
            out.emit(&sent, || sent_line(&sent))
        }
    }
}

fn sent_line(d: &Draft) -> String {
    match &d.receipt {
        Some(r) => format!(
            "Sent {} to {}:{} — {}",
            d.id,
            d.target.channel,
            d.target.address,
            r.url.clone().unwrap_or_else(|| r.external_id.clone())
        ),
        None => format!("Draft {} is {}.", d.id, d.status),
    }
}

// ---- pull requests -----------------------------------------------------------------------------

/// `https://github.com/acme/api/pull/17`, `acme/api#17`, `github:acme/api#17`.
async fn mark_ready(app: &App, pr: &str, actor: Option<&str>, out: &Out) -> Result<()> {
    let who = app.actor(actor)?;
    let done = ronin_scheduler::mark_ready(&app.services, pr, &who, "ronin pr mark-ready").await?;
    let pr = &done.pull_request;
    out.emit(pr, || {
        if done.changed {
            format!("{} is ready for review (marked by {who}).", pr.url)
        } else {
            format!("{} is already {} (not a draft); nothing to do.", pr.url, pr.state)
        }
    })
}

async fn pr_sync(app: &App, out: &Out) -> Result<ExitCode> {
    let report = ronin_scheduler::sync_pull_requests(&app.services).await?;
    out.emit(&report, || {
        let mut text = format!(
            "Checked {} open pull request(s); {} changed.
",
            report.checked,
            report.updated.len()
        );
        for line in &report.updated {
            text.push_str(&format!(
                "  {line}
"
            ));
        }
        for line in &report.failed {
            text.push_str(&format!(
                "  could not read {line}
"
            ));
        }
        text
    })?;
    Ok(if report.failed.is_empty() {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    })
}

// ---- triggers ----------------------------------------------------------------------------------

async fn triggers_cmd(app: &App, cmd: TriggersCmd, out: &Out) -> Result<ExitCode> {
    let Some(triggers) = app.scheduler.triggers() else {
        let why: Vec<&str> = app
            .notes
            .iter()
            .filter(|n| n.contains("triggers"))
            .map(String::as_str)
            .collect();
        return Err(RoninError::Config(format!(
            "no triggers configured: add [triggers.github], with [trackers.github] and the github_token secret{}",
            if why.is_empty() {
                String::new()
            } else {
                format!(" ({})", why.join("; "))
            }
        )));
    };
    let queue = matches!(cmd, TriggersCmd::Poll { .. });
    let reports = triggers.poll(&app.scheduler, queue).await?;
    let mut ran: Vec<serde_json::Value> = Vec::new();
    if let TriggersCmd::Poll { run: true } = cmd {
        let queued: Vec<RunId> = reports
            .iter()
            .flat_map(|r| &r.outcomes)
            .filter_map(|o| match o.decision {
                ronin_scheduler::TriggerDecision::Queued { run, .. } => Some(run),
                _ => None,
            })
            .collect();
        for id in queued {
            match app.scheduler.run_now(id).await {
                Ok(report) => ran.push(json!({ "run": id.to_string(), "state": report.run.state })),
                Err(e) => {
                    ran.push(json!({ "run": id.to_string(), "error": app.services.redactor.scrub(&e.to_string()) }))
                }
            }
        }
    }
    let failed = reports.iter().any(|r| !r.failed.is_empty());
    let value = json!({ "reports": reports, "ran": ran });
    out.emit(&value, || {
        let mut text = String::new();
        for r in &reports {
            text.push_str(&format!(
                "{}: read {} event(s), {} new for Ronin.\n",
                r.source,
                r.polled,
                r.outcomes.len()
            ));
            for o in &r.outcomes {
                let e = &o.event;
                let who = format!("@{} by {}", e.actor, e.kind);
                text.push_str(&match &o.decision {
                    ronin_scheduler::TriggerDecision::Queued { run, mode } => {
                        format!("  queued    {} {mode} run {run} ({who})\n", e.key())
                    }
                    ronin_scheduler::TriggerDecision::WouldQueue { mode } => {
                        format!("  would run {} {mode} ({who})\n", e.key())
                    }
                    ronin_scheduler::TriggerDecision::Refused { reason } => {
                        format!("  refused   {} ({who}): {reason}\n", e.key())
                    }
                });
            }
            for f in &r.failed {
                text.push_str(&format!("  could not read: {f}\n"));
            }
        }
        for r in &ran {
            match (r.get("state"), r.get("error")) {
                (Some(state), _) => text.push_str(&format!(
                    "Ran {}: {}\n",
                    r["run"].as_str().unwrap_or_default(),
                    state.as_str().unwrap_or_default()
                )),
                (None, Some(error)) => text.push_str(&format!(
                    "Run {} failed: {}\n",
                    r["run"].as_str().unwrap_or_default(),
                    error.as_str().unwrap_or_default()
                )),
                _ => {}
            }
        }
        if queue
            && ran.is_empty()
            && reports.iter().any(|r| {
                r.outcomes
                    .iter()
                    .any(|o| matches!(o.decision, ronin_scheduler::TriggerDecision::Queued { .. }))
            })
        {
            text.push_str(
                "Queued runs start under `ronin serve`; `ronin triggers poll --run` runs them here instead.\n",
            );
        }
        text
    })?;
    Ok(if failed { ExitCode::FAILURE } else { ExitCode::SUCCESS })
}

// ---- serve -------------------------------------------------------------------------------------

/// `ronin mcp`: MCP over stdin/stdout until the client closes it. Nothing else may write to
/// stdout here (logs go to stderr).
async fn mcp(app: &App, read_only: bool) -> Result<()> {
    let section = &app.loaded.config.mcp;
    let max_cost = section
        .max_cost_usd
        .map(|usd| {
            if usd.is_finite() && usd > 0.0 {
                Ok(Usd::from_dollars(usd))
            } else {
                Err(RoninError::Config(
                    "[mcp] max_cost_usd must be a positive number".into(),
                ))
            }
        })
        .transpose()?;
    let config = ronin_mcp::McpConfig {
        read_only: read_only || section.read_only,
        default_tracker: app.loaded.default_tracker(),
        default_budget: app.loaded.config.budget.clone(),
        max_cost,
        max_wait_secs: section.max_wait_secs,
    };
    tracing::info!(read_only = config.read_only, "serving MCP on stdio");
    let server = ronin_mcp::McpServer::new(app.scheduler.clone(), config);
    server
        .serve(tokio::io::BufReader::new(tokio::io::stdin()), tokio::io::stdout())
        .await
}

async fn serve(
    app: &App,
    api: bool,
    bind: Option<std::net::SocketAddr>,
    no_scheduler: bool,
    exit_with_stdin: bool,
) -> Result<()> {
    let (stop_tx, stop_rx) = tokio::sync::watch::channel(false);
    let stopped = |mut rx: tokio::sync::watch::Receiver<bool>| async move {
        let _ = rx.wait_for(|stop| *stop).await;
    };
    let mut tasks = tokio::task::JoinSet::new();

    if !no_scheduler {
        let recovered = app.scheduler.recover_interrupted().await?;
        if !recovered.is_empty() {
            eprintln!("Resuming {} interrupted run(s).", recovered.len());
        }
        let scheduler = app.scheduler.clone();
        let stop = stopped(stop_rx.clone());
        tasks.spawn(async move { scheduler.serve(stop).await });
        eprintln!(
            "Scheduler running (send policy: {}). Queue work with `ronin run KEY --mode …`.",
            app.services.gate.config().mode
        );
    }
    if api {
        let addr = bind.unwrap_or(app.loaded.config.api.bind);
        let token = app.secrets.get("api_token").await?;
        if token.is_none() {
            eprintln!("API is read-only: set the api_token secret to allow approvals and changes over HTTP.");
        }
        let config = ronin_api::ApiConfig {
            token,
            default_budget: app.loaded.config.budget.clone(),
            default_tracker: app.loaded.default_tracker(),
        };
        let scheduler = app.scheduler.clone();
        let stop = stopped(stop_rx.clone());
        tasks.spawn(async move { ronin_api::serve(addr, scheduler, config, stop).await });
        eprintln!("Dashboard: http://{addr}/");
    }

    // The app that started us holds our stdin; when it goes, the pipe closes and we stop.
    let parent_gone = async {
        if !exit_with_stdin {
            return std::future::pending::<()>().await;
        }
        let mut stdin = tokio::io::stdin();
        let mut buf = [0u8; 256];
        while matches!(tokio::io::AsyncReadExt::read(&mut stdin, &mut buf).await, Ok(n) if n > 0) {}
    };
    let first = tokio::select! {
        _ = tokio::signal::ctrl_c() => None,
        () = parent_gone => None,
        done = tasks.join_next() => done,
    };
    eprintln!("Shutting down; running work goes back to the queue.");
    let _ = stop_tx.send(true);
    let mut result = match first {
        Some(Ok(r)) => r,
        Some(Err(e)) => Err(RoninError::Other(format!("server task: {e}"))),
        None => Ok(()),
    };
    while let Some(done) = tasks.join_next().await {
        if let Ok(Err(e)) = done
            && result.is_ok()
        {
            result = Err(e);
        }
    }
    result
}

// ---- audit -------------------------------------------------------------------------------------

fn audit_line(e: &ronin_core::audit::SealedAuditEntry) -> String {
    let a = &e.entry;
    let actor = match &a.actor {
        Actor::Human { id } => format!("human:{id}"),
        Actor::Ronin { .. } => "ronin".into(),
        Actor::System => "system".into(),
    };
    format!(
        "{:>6}  {}  {:<14} {:<18} {}",
        e.seq,
        a.at.format("%Y-%m-%d %H:%M:%S"),
        clip(&actor, 14),
        a.action.to_string(),
        a.subject
    )
}

async fn audit_cmd(app: &App, cmd: AuditCmd, out: &Out) -> Result<ExitCode> {
    let store = &app.services.store;
    match cmd {
        AuditCmd::Verify => match store.verify_audit().await {
            Ok(n) => {
                out.emit(&json!({ "ok": true, "entries": n }), || {
                    format!("Audit chain intact: {n} entries.")
                })?;
                Ok(ExitCode::SUCCESS)
            }
            Err(e @ RoninError::AuditChain { .. }) => {
                out.emit(&json!({ "ok": false, "error": e.to_string() }), || {
                    format!("AUDIT CHAIN BROKEN: {e}")
                })?;
                Ok(ExitCode::FAILURE)
            }
            Err(e) => Err(e),
        },
        AuditCmd::Tail { lines, follow } => {
            let head = store.audit_head().await?.map_or(0, |e| e.seq);
            let mut after = head.saturating_sub(lines);
            loop {
                let entries = store.list_audit(after, 500).await?;
                for e in &entries {
                    if out.json {
                        println!("{}", serde_json::to_string(e)?);
                    } else {
                        println!("{}", audit_line(e));
                    }
                }
                if let Some(last) = entries.last() {
                    after = last.seq;
                }
                if !follow {
                    return Ok(ExitCode::SUCCESS);
                }
                tokio::select! {
                    _ = tokio::signal::ctrl_c() => return Ok(ExitCode::SUCCESS),
                    () = tokio::time::sleep(Duration::from_secs(1)) => {}
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ronin_scheduler::parse_pr_ref;

    #[test]
    fn every_reads_minutes_and_hours() {
        assert_eq!(minutes("15m").unwrap(), 15);
        assert_eq!(minutes("1h").unwrap(), 60);
        assert_eq!(minutes("2h30m").unwrap(), 150);
        assert_eq!(minutes("90").unwrap(), 90);
        assert!(minutes("soon").is_err());
    }

    #[test]
    fn at_times_read_as_the_next_time_the_clock_shows_them() {
        use chrono::TimeZone;
        let now = chrono::Local.with_ymd_and_hms(2026, 12, 6, 14, 0, 0).unwrap();
        let shown = |text: &str| {
            start_time(text, now)
                .unwrap()
                .with_timezone(&chrono::Local)
                .format("%Y-%m-%d %H:%M")
                .to_string()
        };
        assert_eq!(shown("15:00"), "2026-12-06 15:00");
        assert_eq!(shown("09:00"), "2026-12-07 09:00", "already past today: tomorrow");
        assert_eq!(shown("2026-12-24 09:30"), "2026-12-24 09:30");
        assert!(start_time("2026-12-24T09:30:00Z", now).is_ok());
        assert!(start_time("tomorrow", now).is_err());
    }

    #[test]
    fn pr_refs() {
        let (repo, n) = parse_pr_ref("https://github.com/acme/api/pull/17").unwrap();
        assert_eq!((repo.to_string().as_str(), n), ("github:acme/api", 17));
        let (repo, n) = parse_pr_ref("https://github.com/acme/api/pull/17/files").unwrap();
        assert_eq!((repo.name.as_str(), n), ("api", 17));
        let (repo, n) = parse_pr_ref("acme/api#9").unwrap();
        assert_eq!((repo.owner.as_str(), n), ("acme", 9));
        assert!(parse_pr_ref("acme/api").is_err());
        assert!(parse_pr_ref("https://github.com/acme/api/issues/3").is_err());
    }

    #[test]
    fn cli_parses() {
        use clap::CommandFactory;
        Cli::command().debug_assert();
        let cli = Cli::try_parse_from([
            "ronin",
            "run",
            "PROJ-42",
            "--mode",
            "development",
            "--wait",
            "--allow-sensitive",
        ])
        .unwrap();
        assert!(matches!(
            cli.command,
            Command::Run(RunArgs {
                allow_sensitive: true,
                wait: true,
                ..
            })
        ));
        assert!(
            Cli::try_parse_from(["ronin", "run", "PROJ-42", "--mode", "development", "--allow-sensitive"]).is_err()
        );
        assert!(Cli::try_parse_from(["ronin", "run", "PROJ-42", "--mode", "nonsense"]).is_err());
        assert!(Cli::try_parse_from(["ronin", "--send-policy", "yolo", "runs", "list"]).is_err());
    }
}
