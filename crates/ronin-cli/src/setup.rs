//! `ronin setup`: the first run, on one screen.
//!
//! Setup looks at the folder and the machine first ([`detect`]):
//!
//! * the git remote (GitHub or Azure Repos) and the ticket keys in recent commits;
//! * coding agents and CLIs on `PATH`, and sign-ins it can reuse: the GitHub CLI and the Azure
//!   CLI;
//! * API keys already set, `ANTHROPIC_API_KEY` and `OPENAI_API_KEY` included, and a local Ollama;
//! * who you are: git's name and email, the OS user and the computer name. These are shown and
//!   used locally only (the Jira email, the Jira site guess); nothing is sent anywhere.
//!
//! From that it proposes a complete setup ([`propose`]) and shows it as one numbered screen:
//! Enter accepts it, a number changes that line or ticks it. Then it asks only for what it could
//! not find (often nothing) and writes the config.
//!
//! Nothing is written, installed or signed in before the screen is accepted. Installing a CLI
//! starts unticked. `ronin setup --yes` takes the proposal without a question.
//!
//! Questions go through [`Prompt`], actions on the machine through [`Machine`], so tests script
//! both. Piped answers work (`ronin setup < answers.txt`): one line per question.

use std::collections::BTreeMap;
use std::io::{BufRead, IsTerminal, Read as _, Write};
use std::path::{Path, PathBuf};
use std::time::Duration;

use ronin_core::secret::{Secret, SecretStore};
use ronin_core::{Result, RoninError};

use crate::config::DEFAULT_FILE;
use crate::logins;
use crate::secrets::Secrets;

/// Invalid answers in a row before setup gives up (piped input never improves).
const MAX_TRIES: usize = 5;
const DEFAULT_BUDGET: &str = "5.0";
const OLLAMA_URL: &str = "http://localhost:11434/v1";

/// Where questions go and answers come from.
pub trait Prompt {
    /// One answer, trimmed. End of input cancels setup.
    fn line(&mut self, question: &str) -> Result<String>;
    /// Like `line`, without echoing what is typed.
    fn hidden(&mut self, question: &str) -> Result<String>;
    fn say(&mut self, text: &str);
}

/// The terminal: questions on stderr, answers from stdin; hidden input when stdin is a terminal.
pub struct Terminal {
    tty: bool,
}

impl Terminal {
    pub fn new() -> Self {
        Self {
            tty: std::io::stdin().is_terminal(),
        }
    }
}

/// What setup returns when you press q on the screen: a choice, not a failure, so
/// `ronin setup` says it calmly (see [`is_quit`]).
const QUIT: &str = "you quit setup; nothing was written";

/// Did setup end because you pressed q?
pub fn is_quit(e: &RoninError) -> bool {
    matches!(e, RoninError::InvalidInput(m) if m == QUIT)
}

/// The line number in a screen answer: its only number, so `8`, `a 8`, `tick 8`, `#8` and `8.`
/// all mean line 8. None for no number or more than one.
fn line_number(answer: &str) -> Option<usize> {
    let mut numbers = answer.split(|c: char| !c.is_ascii_digit()).filter(|s| !s.is_empty());
    let first = numbers.next()?;
    if numbers.next().is_some() {
        return None;
    }
    first.parse().ok()
}

fn cancelled() -> RoninError {
    RoninError::invalid_input("setup cancelled: no answer (end of input); nothing was written")
}

impl Prompt for Terminal {
    fn line(&mut self, question: &str) -> Result<String> {
        eprint!("{question} ");
        let _ = std::io::stderr().flush();
        let mut buf = String::new();
        if std::io::stdin().lock().read_line(&mut buf)? == 0 {
            eprintln!();
            return Err(cancelled());
        }
        if !self.tty {
            eprintln!();
        }
        Ok(buf.trim().to_string())
    }

    fn hidden(&mut self, question: &str) -> Result<String> {
        if self.tty {
            return Ok(rpassword::prompt_password(format!("{question} "))?.trim().to_string());
        }
        self.line(question)
    }

    fn say(&mut self, text: &str) {
        eprintln!("{text}");
    }
}

// ---- asking ------------------------------------------------------------------------------------

fn ask(p: &mut dyn Prompt, question: &str, default: &str) -> Result<String> {
    let shown = if default.is_empty() {
        format!("{question}:")
    } else {
        format!("{question} [{default}]:")
    };
    let answer = p.line(&shown)?;
    Ok(if answer.is_empty() { default.to_string() } else { answer })
}

fn give_up(question: &str) -> RoninError {
    RoninError::invalid_input(format!(
        "setup cancelled: no valid answer to \"{question}\"; nothing was written"
    ))
}

/// Asks until `check` accepts the answer (it may normalise it), at most [`MAX_TRIES`] times.
fn ask_valid(
    p: &mut dyn Prompt,
    question: &str,
    default: &str,
    check: impl Fn(&str) -> std::result::Result<String, String>,
) -> Result<String> {
    for _ in 0..MAX_TRIES {
        let answer = ask(p, question, default)?;
        match check(&answer) {
            Ok(value) => return Ok(value),
            Err(why) => p.say(&format!("  {why}")),
        }
    }
    Err(give_up(question))
}

fn confirm(p: &mut dyn Prompt, question: &str, default: bool) -> Result<bool> {
    let hint = if default { "Y/n" } else { "y/N" };
    for _ in 0..MAX_TRIES {
        match p.line(&format!("{question} [{hint}]"))?.to_ascii_lowercase().as_str() {
            "" => return Ok(default),
            "y" | "yes" => return Ok(true),
            "n" | "no" => return Ok(false),
            _ => p.say("  Answer y or n."),
        }
    }
    Err(give_up(question))
}

/// A numbered choice; returns the index. Accepts the number or the start of an option's label.
fn choose(p: &mut dyn Prompt, question: &str, options: &[String], default: usize) -> Result<usize> {
    let mut text = question.to_string();
    for (i, option) in options.iter().enumerate() {
        text.push_str(&format!("\n  {}) {option}", i + 1));
    }
    p.say(&text);
    let default_label = (default + 1).to_string();
    let n = options.len();
    let pick = ask_valid(p, "Choose", &default_label, |a| {
        if let Ok(i) = a.parse::<usize>()
            && (1..=n).contains(&i)
        {
            return Ok(i.to_string());
        }
        let lower = a.to_ascii_lowercase();
        let matches: Vec<usize> = options
            .iter()
            .enumerate()
            .filter(|(_, o)| o.to_ascii_lowercase().starts_with(&lower))
            .map(|(i, _)| i + 1)
            .collect();
        match matches.as_slice() {
            [one] => Ok(one.to_string()),
            _ => Err(format!("Answer a number from 1 to {n}.")),
        }
    })?;
    Ok(pick.parse::<usize>().unwrap_or(default + 1) - 1)
}

// ---- what the folder and the machine tell us ---------------------------------------------------

/// The repository `ronin setup` was run in, if any.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RepoGuess {
    /// `origin` is on github.com.
    GitHub { owner: String, name: String },
    /// A git checkout with no GitHub remote.
    Local(PathBuf),
}

/// `origin` on Azure Repos: the organization and team project its boards live in.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AzureRemote {
    pub org: String,
    pub project: String,
}

/// A CLI whose sign-in Ronin can reuse.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, serde::Serialize)]
pub struct CliState {
    pub installed: bool,
    pub signed_in: bool,
}

/// Who runs setup. Shown on the screen and used for defaults only; never sent anywhere.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Identity {
    /// `git config user.name`.
    pub name: Option<String>,
    /// `git config user.email`.
    pub email: Option<String>,
    pub os_user: Option<String>,
    pub host: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Cli {
    GitHub,
    Azure,
}

impl Cli {
    pub fn program(self) -> &'static str {
        match self {
            Self::GitHub => "gh",
            Self::Azure => "az",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::GitHub => "GitHub CLI",
            Self::Azure => "Azure CLI",
        }
    }

    /// The CLI's own browser sign-in.
    pub fn login_args(self) -> &'static [&'static str] {
        match self {
            Self::GitHub => &[
                "auth",
                "login",
                "--web",
                "--hostname",
                "github.com",
                "--git-protocol",
                "https",
            ],
            Self::Azure => &["login"],
        }
    }
}

/// The OS package manager setup may install a CLI with, when you tick it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PackageManager {
    Winget,
    Brew,
}

impl PackageManager {
    pub fn install_command(self, cli: Cli) -> &'static [&'static str] {
        match (self, cli) {
            (Self::Winget, Cli::GitHub) => &["winget", "install", "--id", "GitHub.cli", "--exact"],
            (Self::Winget, Cli::Azure) => &["winget", "install", "--id", "Microsoft.AzureCLI", "--exact"],
            (Self::Brew, Cli::GitHub) => &["brew", "install", "gh"],
            (Self::Brew, Cli::Azure) => &["brew", "install", "azure-cli"],
        }
    }
}

/// Facts gathered before the screen; tests build them by hand.
#[derive(Debug, Clone, Default)]
pub struct Detected {
    pub cwd: PathBuf,
    /// Where a config is found from any folder (see [`user_config_file`]).
    pub user_config: Option<PathBuf>,
    pub repo: Option<RepoGuess>,
    /// The top of the git checkout `cwd` is in.
    pub git_root: Option<PathBuf>,
    pub azure_remote: Option<AzureRemote>,
    /// The ticket key that recent commits and branches mention most (`PROJ` in `PROJ-12`).
    pub issue_key: Option<String>,
    /// Coding agents found on `PATH`, by engine name (`claude_code`, `codex`, `gemini`, `copilot`,
    /// `aider`).
    pub agents: Vec<&'static str>,
    /// Secrets already set, with where from (`OS keyring`, `environment (ANTHROPIC_API_KEY)`…).
    pub set_secrets: BTreeMap<String, String>,
    pub gh: CliState,
    pub az: CliState,
    /// Models a local Ollama serves; empty when none answers.
    pub ollama: Vec<String>,
    pub package_manager: Option<PackageManager>,
    /// npm is on PATH: the Codex CLI, Gemini CLI and Copilot CLI install with it.
    pub npm: bool,
    /// The Claude desktop app is installed, with its own copy of Claude Code: private to the app,
    /// not on PATH, so Ronin can't use it (see [`claude_app_found`]).
    pub claude_app: bool,
    pub identity: Identity,
    /// This `ronin` executable, for registering it with Claude Code.
    pub exe: PathBuf,
    /// A person at a terminal: browser sign-ins and installs are offered only then.
    pub interactive: bool,
}

/// One `owner` or `name` of a GitHub repository: no path tricks.
fn part_ok(s: &str) -> bool {
    !s.is_empty()
        && s != "."
        && s != ".."
        && s.chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
}

/// `owner/name` from a GitHub remote URL (https, ssh or scp-like).
pub fn github_repo_of(url: &str) -> Option<(String, String)> {
    let url = url.trim();
    let rest = [
        "https://github.com/",
        "http://github.com/",
        "ssh://git@github.com/",
        "git@github.com:",
    ]
    .iter()
    .find_map(|prefix| url.strip_prefix(prefix))?;
    let rest = rest.trim_end_matches('/');
    let rest = rest.strip_suffix(".git").unwrap_or(rest);
    let (owner, name) = rest.split_once('/')?;
    (part_ok(owner) && part_ok(name)).then(|| (owner.to_string(), name.to_string()))
}

/// The organization and project of an Azure Repos remote: `https://dev.azure.com/{org}/{project}/_git/{repo}`
/// (with or without `user@`), `git@ssh.dev.azure.com:v3/{org}/{project}/{repo}` or
/// `https://{org}.visualstudio.com/{project}/_git/{repo}`.
pub fn azure_repo_of(url: &str) -> Option<AzureRemote> {
    let url = url.trim();
    let (org, rest) = if let Some(rest) = url.strip_prefix("git@ssh.dev.azure.com:v3/") {
        rest.split_once('/')?
    } else {
        let rest = url.strip_prefix("https://")?;
        let rest = rest.split_once('@').map_or(rest, |(_, r)| r);
        if let Some(rest) = rest.strip_prefix("dev.azure.com/") {
            rest.split_once('/')?
        } else {
            let (host, rest) = rest.split_once('/')?;
            (host.strip_suffix(".visualstudio.com")?, rest)
        }
    };
    let rest = rest.strip_prefix("DefaultCollection/").unwrap_or(rest);
    let project = rest.split('/').next()?.replace("%20", " ");
    let ok = |s: &str| !s.trim().is_empty() && !s.contains(['/', '\\', '?', '#']) && s != "_git";
    (ok(org) && ok(&project)).then(|| AzureRemote {
        org: org.to_string(),
        project,
    })
}

/// The ticket key mentioned most in `text` (commit subjects, branch names), if any appears twice.
pub fn issue_key_of(text: &str) -> Option<String> {
    let mut counts: BTreeMap<&str, usize> = BTreeMap::new();
    for word in text.split(|c: char| !(c.is_ascii_alphanumeric() || c == '-')) {
        let Some((key, number)) = word.split_once('-') else {
            continue;
        };
        let key_ok = (2..=10).contains(&key.len())
            && key.starts_with(|c: char| c.is_ascii_uppercase())
            && key.chars().all(|c| c.is_ascii_uppercase() || c.is_ascii_digit());
        let number = number.split('-').next().unwrap_or("");
        if key_ok && !number.is_empty() && number.chars().all(|c| c.is_ascii_digit()) {
            *counts.entry(key).or_default() += 1;
        }
    }
    counts
        .into_iter()
        .filter(|(_, n)| *n >= 2)
        .max_by_key(|(_, n)| *n)
        .map(|(k, _)| k.to_string())
}

/// `https://acme.atlassian.net` from `you@acme.com`; nothing for webmail addresses.
pub fn jira_site_guess(email: &str) -> Option<String> {
    const WEBMAIL: &[&str] = &[
        "gmail",
        "googlemail",
        "outlook",
        "hotmail",
        "live",
        "yahoo",
        "icloud",
        "me",
        "proton",
        "protonmail",
        "aol",
        "gmx",
        "yandex",
        "zoho",
        "mail",
        "users",
    ];
    let domain = email.trim().rsplit_once('@')?.1.to_ascii_lowercase();
    let labels: Vec<&str> = domain.split('.').filter(|l| !l.is_empty()).collect();
    let name = match labels.as_slice() {
        [.., name, second, _tld] if matches!(*second, "co" | "com" | "org" | "net" | "ac" | "gov") => *name,
        [.., name, _tld] => *name,
        _ => return None,
    };
    let ok = !name.is_empty() && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '-');
    (ok && !WEBMAIL.contains(&name)).then(|| format!("https://{name}.atlassian.net"))
}

/// The per-user config: `%APPDATA%\ronin\config.toml` on Windows,
/// `~/Library/Application Support/ronin/config.toml` on macOS, `$XDG_CONFIG_HOME/ronin/config.toml`
/// (else `~/.config/ronin/config.toml`) elsewhere. `ronin` reads it when there is no
/// `./config.toml` and no `--config`.
pub fn user_config_file(env: impl Fn(&str) -> Option<String>) -> Option<PathBuf> {
    let set = |k: &str| env(k).filter(|v| !v.trim().is_empty()).map(PathBuf::from);
    let dir = if cfg!(windows) {
        set("APPDATA")
    } else if cfg!(target_os = "macos") {
        set("HOME").map(|h| h.join("Library").join("Application Support"))
    } else {
        set("XDG_CONFIG_HOME").or_else(|| set("HOME").map(|h| h.join(".config")))
    }?;
    Some(dir.join("ronin").join(DEFAULT_FILE))
}

fn git(cwd: &Path, args: &[&str]) -> Option<String> {
    let out = std::process::Command::new("git")
        .arg("-C")
        .arg(cwd)
        .args(args)
        .output()
        .ok()?;
    out.status
        .success()
        .then(|| String::from_utf8_lossy(&out.stdout).trim().to_string())
        .filter(|s| !s.is_empty())
}

fn env_var(name: &str) -> Option<String> {
    std::env::var(name)
        .ok()
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
}

fn hostname() -> Option<String> {
    env_var("COMPUTERNAME")
        .or_else(|| env_var("HOSTNAME"))
        .or_else(|| {
            std::fs::read_to_string("/etc/hostname")
                .ok()
                .map(|h| h.trim().to_string())
                .filter(|h| !h.is_empty())
        })
        .or_else(|| {
            let out = std::process::Command::new("hostname").output().ok()?;
            let name = String::from_utf8_lossy(&out.stdout).trim().to_string();
            (out.status.success() && !name.is_empty()).then_some(name)
        })
}

/// The models a local Ollama serves (`GET /api/tags` on 127.0.0.1:11434), or none.
fn ollama_models() -> Vec<String> {
    ollama_running().unwrap_or_default()
}

/// The chat models of the Ollama on this computer; `None` when it isn't answering.
pub fn ollama_running() -> Option<Vec<String>> {
    use std::net::{SocketAddr, TcpStream};
    let addr = SocketAddr::from(([127, 0, 0, 1], 11434));
    let mut stream = TcpStream::connect_timeout(&addr, Duration::from_millis(300)).ok()?;
    let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(2)));
    stream
        .write_all(b"GET /api/tags HTTP/1.0\r\nHost: 127.0.0.1\r\n\r\n")
        .ok()?;
    let mut response = Vec::new();
    let _ = stream.take(1 << 20).read_to_end(&mut response);
    response.starts_with(b"HTTP/").then(|| ollama_tags(&response))
}

/// Is `base_url` the Ollama on this computer (its default port, 11434)?
pub fn is_local_ollama(base_url: &str) -> bool {
    base_url.contains("://localhost:11434") || base_url.contains("://127.0.0.1:11434")
}

/// Chat models from an Ollama `/api/tags` HTTP response; embedding models are left out.
fn ollama_tags(response: &[u8]) -> Vec<String> {
    #[derive(serde::Deserialize)]
    struct Tags {
        models: Vec<Model>,
    }
    #[derive(serde::Deserialize)]
    struct Model {
        name: String,
    }
    let text = String::from_utf8_lossy(response);
    let Some((_, body)) = text.split_once("\r\n\r\n") else {
        return Vec::new();
    };
    serde_json::from_str::<Tags>(body)
        .map(|t| {
            t.models
                .into_iter()
                .map(|m| m.name)
                .filter(|n| !n.trim().is_empty() && !n.contains("embed"))
                .collect()
        })
        .unwrap_or_default()
}

/// Looks at the folder and the machine. Runs `git`, `gh auth token` and `az account show`
/// (read-only), reads `PATH` and asks a local Ollama for its models; installs and changes nothing.
pub async fn detect(secrets: &Secrets) -> Result<Detected> {
    let cwd = std::env::current_dir()?;
    let git_root = git(&cwd, &["rev-parse", "--show-toplevel"]).map(PathBuf::from);
    let remote = git(&cwd, &["remote", "get-url", "origin"]);
    let repo = match remote.as_deref().and_then(github_repo_of) {
        Some((owner, name)) => Some(RepoGuess::GitHub { owner, name }),
        None => git_root.clone().map(RepoGuess::Local),
    };
    let azure_remote = remote.as_deref().and_then(azure_repo_of);
    let issue_key = git_root.as_ref().and_then(|_| {
        let subjects = git(&cwd, &["log", "-n", "200", "--format=%s"]).unwrap_or_default();
        let branches = git(&cwd, &["branch", "--format=%(refname:short)"]).unwrap_or_default();
        issue_key_of(&format!("{subjects}\n{branches}"))
    });
    let agents = [
        ("claude", "claude_code"),
        ("codex", "codex"),
        ("gemini", "gemini"),
        ("copilot", "copilot"),
        ("aider", "aider"),
    ]
    .into_iter()
    .filter(|(program, _)| logins::on_path(program))
    .map(|(_, engine)| engine)
    .collect();
    let set_secrets = secrets
        .status()
        .await?
        .into_iter()
        .filter_map(|(name, source)| source.map(|s| (name.to_string(), s.to_string())))
        .collect();
    let gh_installed = logins::installed("gh");
    let gh = CliState {
        installed: gh_installed,
        signed_in: gh_installed && logins::github_cli_token().await.is_some(),
    };
    let az_installed = logins::installed("az");
    let az = CliState {
        installed: az_installed,
        signed_in: az_installed && logins::azure_cli_signed_in().await,
    };
    let package_manager = if cfg!(windows) && logins::on_path("winget") {
        Some(PackageManager::Winget)
    } else if logins::on_path("brew") {
        Some(PackageManager::Brew)
    } else {
        None
    };
    let identity = Identity {
        name: git(&cwd, &["config", "user.name"]),
        email: git(&cwd, &["config", "user.email"]),
        os_user: env_var("USERNAME").or_else(|| env_var("USER")),
        host: hostname(),
    };
    let ollama = tokio::task::spawn_blocking(ollama_models).await.unwrap_or_default();
    Ok(Detected {
        user_config: user_config_file(|k| std::env::var(k).ok()),
        repo,
        git_root,
        azure_remote,
        issue_key,
        agents,
        set_secrets,
        gh,
        az,
        ollama,
        package_manager,
        npm: logins::on_path("npm"),
        claude_app: claude_app_found(std::env::var_os("LOCALAPPDATA").map(PathBuf::from).as_deref()),
        identity,
        exe: std::env::current_exe().unwrap_or_else(|_| PathBuf::from("ronin")),
        interactive: std::io::stdin().is_terminal() && std::io::stderr().is_terminal(),
        cwd,
    })
}

/// What `ronin setup --detect` prints: the sign-ins, keys, agents and models found, for a window
/// (the desktop app's first-launch screen and Settings) to show. Secret values never appear, only
/// where each is set; neither do the git email or the computer's name.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct Found {
    /// The config Ronin reads from any folder, when it exists: none means first run.
    pub config: Option<PathBuf>,
    pub github_cli: CliState,
    pub azure_cli: CliState,
    /// Coding agents on PATH, by engine name.
    pub agents: Vec<&'static str>,
    /// Secret name to where it is set (`OS keyring`, `environment (…)`).
    pub secrets: BTreeMap<String, String>,
    /// Models a local Ollama serves.
    pub ollama: Vec<String>,
    /// `winget` or `brew`, when one can install the GitHub or Azure CLI.
    pub package_manager: Option<&'static str>,
    pub claude_app: bool,
    /// The sign-in name on this computer.
    pub os_user: Option<String>,
    /// `git config user.name`.
    pub git_name: Option<String>,
}

impl From<&Detected> for Found {
    fn from(d: &Detected) -> Self {
        Self {
            config: d.user_config.clone().filter(|p| p.is_file()),
            github_cli: d.gh,
            azure_cli: d.az,
            agents: d.agents.clone(),
            secrets: d.set_secrets.clone(),
            ollama: d.ollama.clone(),
            package_manager: d.package_manager.map(|m| match m {
                PackageManager::Winget => "winget",
                PackageManager::Brew => "brew",
            }),
            claude_app: d.claude_app,
            os_user: d.identity.os_user.clone(),
            git_name: d.identity.name.clone(),
        }
    }
}

// ---- the proposal ------------------------------------------------------------------------------

/// The model Ronin thinks with.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Provider {
    OpenAi {
        model: String,
    },
    Anthropic {
        model: String,
    },
    /// An OpenAI-compatible server: Ollama, vLLM, LM Studio, a gateway.
    Compatible {
        url: String,
        model: String,
    },
}

impl Provider {
    fn is_local(&self) -> bool {
        matches!(self, Self::Compatible { url, .. } if url.contains("://localhost") || url.contains("://127.0.0.1"))
    }
}

/// Where the tickets are. `repo` is the trackers' repo mapping target: `github:owner/name` or
/// `local_git:<path>`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Tracker {
    None,
    GitHub {
        repos: Vec<String>,
    },
    Jira {
        url: String,
        cloud: bool,
        email: Option<String>,
        project: String,
        repo: String,
    },
    Azure {
        url: String,
        project: String,
        repo: String,
    },
    Linear {
        team: String,
        repo: String,
    },
}

/// Everything the screen shows, as chosen so far.
#[derive(Debug, Clone)]
pub struct Choices {
    pub path: PathBuf,
    pub provider: Provider,
    pub tracker: Tracker,
    /// `None`: Ronin's built-in engine; else an agent's engine name.
    pub engine: Option<&'static str>,
    /// USD, as TOML writes it (`5.0`).
    pub budget: String,
    pub triggers: bool,
    pub slack: bool,
    pub gitignore: bool,
    pub mcp: bool,
    pub install_gh: bool,
    pub sign_in_gh: bool,
    pub install_az: bool,
    pub sign_in_az: bool,
    /// `engine` is not installed yet: setup installs it after the screen.
    pub install_agent: bool,
}

impl Choices {
    /// Draft pull requests and GitHub reads need a GitHub token.
    fn needs_github(&self) -> bool {
        match &self.tracker {
            Tracker::GitHub { .. } => true,
            Tracker::Jira { repo, .. } | Tracker::Azure { repo, .. } | Tracker::Linear { repo, .. } => {
                repo.starts_with("github:")
            }
            Tracker::None => false,
        }
    }

    fn needs_azure(&self) -> bool {
        matches!(self.tracker, Tracker::Azure { .. })
    }
}

fn local_target(path: &Path) -> String {
    format!("local_git:{}", path.display().to_string().replace('\\', "/"))
}

/// The repository the folder suggests, as a repo mapping target.
fn repo_guess(d: &Detected) -> String {
    match &d.repo {
        Some(RepoGuess::GitHub { owner, name }) => format!("github:{owner}/{name}"),
        Some(RepoGuess::Local(path)) => local_target(path),
        None => String::new(),
    }
}

/// The model setup suggests for a local Ollama: a coding model when there is one.
fn ollama_pick(models: &[String]) -> Option<String> {
    models
        .iter()
        .find(|m| m.contains("coder"))
        .or_else(|| models.first())
        .cloned()
}

/// What setup proposes from what it found; the screen starts from this.
pub fn propose(d: &Detected, target: Option<&Path>) -> Choices {
    let path = target
        .map(Path::to_path_buf)
        .or_else(|| d.user_config.clone())
        .unwrap_or_else(|| d.cwd.join(DEFAULT_FILE));
    let provider = if d.set_secrets.contains_key("anthropic_api_key") {
        Provider::Anthropic {
            model: "claude-opus-5-5".into(),
        }
    } else if d.set_secrets.contains_key("openai_api_key") {
        Provider::OpenAi {
            model: "gpt-4.1".into(),
        }
    } else if let Some(model) = ollama_pick(&d.ollama) {
        Provider::Compatible {
            url: OLLAMA_URL.into(),
            model,
        }
    } else {
        Provider::OpenAi {
            model: "gpt-4.1".into(),
        }
    };
    let tracker = match (&d.repo, &d.azure_remote, &d.git_root) {
        (Some(RepoGuess::GitHub { owner, name }), _, _) => Tracker::GitHub {
            repos: vec![format!("{owner}/{name}")],
        },
        (_, Some(azure), Some(root)) => Tracker::Azure {
            url: format!("https://dev.azure.com/{}", azure.org),
            project: azure.project.clone(),
            repo: local_target(root),
        },
        _ => Tracker::None,
    };
    Choices {
        path,
        provider,
        tracker,
        engine: ["claude_code", "codex", "gemini", "copilot"]
            .into_iter()
            .find(|e| d.agents.contains(e)),
        budget: DEFAULT_BUDGET.into(),
        triggers: true,
        slack: false,
        gitignore: true,
        mcp: true,
        install_gh: false,
        sign_in_gh: true,
        install_az: false,
        sign_in_az: true,
        install_agent: false,
    }
}

// ---- the screen --------------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Line {
    Path,
    Model,
    Tickets,
    Engine,
    Budget,
    Triggers,
    Slack,
    Gitignore,
    Mcp,
    InstallGh,
    SignInGh,
    InstallAz,
    SignInAz,
}

/// The `.gitignore` to add `.ronin/` and `.env` to, when the config sits in a checkout.
fn gitignore_file(d: &Detected, config: &Path) -> Option<PathBuf> {
    let root = d.git_root.as_ref()?;
    let parent = config.parent().map(Path::to_path_buf).unwrap_or_default();
    // Canonical paths: git reports long names where Windows may hand us 8.3 short ones.
    let canon = |p: &Path| std::fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf());
    canon(&parent).starts_with(canon(root)).then(|| root.join(".gitignore"))
}

/// The screen's lines, in order: the five settings, then the boxes that apply.
fn lines(d: &Detected, c: &Choices) -> Vec<Line> {
    let mut out = vec![Line::Path, Line::Model, Line::Tickets, Line::Engine, Line::Budget];
    if matches!(c.tracker, Tracker::GitHub { .. }) {
        out.push(Line::Triggers);
    }
    out.push(Line::Slack);
    if gitignore_file(d, &c.path).is_some() {
        out.push(Line::Gitignore);
    }
    if d.agents.contains(&"claude_code") {
        out.push(Line::Mcp);
    }
    if d.interactive {
        let offer = |needed: bool, cli: CliState, install: bool, secret: &str| {
            let need_login = needed && !cli.signed_in && !d.set_secrets.contains_key(secret);
            (
                need_login && !cli.installed && d.package_manager.is_some(),
                need_login && (cli.installed || install),
            )
        };
        let (install, sign_in) = offer(c.needs_github(), d.gh, c.install_gh, "github_token");
        if install {
            out.push(Line::InstallGh);
        }
        if sign_in {
            out.push(Line::SignInGh);
        }
        let (install, sign_in) = offer(c.needs_azure(), d.az, c.install_az, "azure_devops_pat");
        if install {
            out.push(Line::InstallAz);
        }
        if sign_in {
            out.push(Line::SignInAz);
        }
    }
    out
}

/// A box's state; `None` for the settings lines.
fn ticked(c: &Choices, line: Line) -> Option<bool> {
    Some(match line {
        Line::Triggers => c.triggers,
        Line::Slack => c.slack,
        Line::Gitignore => c.gitignore,
        Line::Mcp => c.mcp,
        Line::InstallGh => c.install_gh,
        Line::SignInGh => c.sign_in_gh,
        Line::InstallAz => c.install_az,
        Line::SignInAz => c.sign_in_az,
        _ => return None,
    })
}

/// Is `line` both on the screen and ticked?
fn on(d: &Detected, c: &Choices, line: Line) -> bool {
    lines(d, c).contains(&line) && ticked(c, line) == Some(true)
}

fn dollars_shown(budget: &str) -> String {
    budget.strip_suffix(".0").unwrap_or(budget).to_string()
}

fn short_target(target: &str) -> String {
    target
        .strip_prefix("github:")
        .or_else(|| target.strip_prefix("local_git:"))
        .unwrap_or(target)
        .to_string()
}

/// The command that installs a coding agent here, from the vendors' documented routes: winget or
/// Homebrew for Claude Code, npm (or Homebrew) for the Codex CLI, npm for the Gemini CLI and the
/// GitHub Copilot CLI. None when this machine has none of them.
fn agent_install(d: &Detected, engine: &str) -> Option<&'static [&'static str]> {
    match (engine, d.package_manager, d.npm) {
        ("claude_code", Some(PackageManager::Winget), _) => {
            Some(&["winget", "install", "--id", "Anthropic.ClaudeCode", "--exact"])
        }
        ("claude_code", Some(PackageManager::Brew), _) => Some(&["brew", "install", "--cask", "claude-code"]),
        ("claude_code", None, true) => Some(&["npm", "install", "-g", "@anthropic-ai/claude-code"]),
        ("codex", Some(PackageManager::Brew), _) => Some(&["brew", "install", "--cask", "codex"]),
        ("codex", _, true) => Some(&["npm", "install", "-g", "@openai/codex"]),
        ("gemini", _, true) => Some(&["npm", "install", "-g", "@google/gemini-cli"]),
        ("copilot", _, true) => Some(&["npm", "install", "-g", "@github/copilot"]),
        _ => None,
    }
}

fn agent_name(engine: &str) -> &'static str {
    match engine {
        "claude_code" => "Claude Code",
        "codex" => "Codex CLI",
        "gemini" => "Gemini CLI",
        "copilot" => "GitHub Copilot CLI",
        _ => "the coding agent",
    }
}

/// Does the Claude desktop app keep its own Claude Code here
/// (`%LOCALAPPDATA%\Claude-Data\claude_*\claude-code\<version>\…`)? That copy belongs to the app:
/// it isn't on PATH and moves with every app update, so setup points to the CLI instead.
fn claude_app_found(local_app_data: Option<&Path>) -> bool {
    let Some(base) = local_app_data else {
        return false;
    };
    std::fs::read_dir(base.join("Claude-Data"))
        .into_iter()
        .flatten()
        .flatten()
        .any(|e| e.file_name().to_string_lossy().starts_with("claude_") && e.path().join("claude-code").is_dir())
}

/// Why the Claude app's Claude Code isn't offered, when the app is here and the CLI isn't.
const CLAUDE_APP_NOTE: &str = "The Claude app has its own Claude Code, but it is private to the app (it moves with \
     every app update), so Ronin can't run it. Install the Claude Code CLI to use Claude here; sign in once \
     with the same Claude account.";

/// What a coding agent needs before Ronin can use it.
fn agent_needs(engine: &str) -> &'static str {
    match engine {
        "claude_code" => "needs a paid Claude plan or an Anthropic API key",
        "codex" => "needs a ChatGPT plan or an OpenAI API key",
        "gemini" => "Google sign-in; has a free tier",
        "copilot" => "needs a GitHub Copilot plan and Node.js 22 or later",
        _ => "",
    }
}

/// The one-time sign-in after installing a coding agent.
fn agent_sign_in(engine: &str) -> &'static str {
    match engine {
        "claude_code" => "Sign in to Claude Code once before the first run: open a new terminal and run `claude`.",
        "codex" => "Sign in to the Codex CLI once before the first run: open a new terminal and run `codex login`.",
        "gemini" => "Sign in to the Gemini CLI once before the first run: open a new terminal and run `gemini`.",
        "copilot" => {
            "Sign in to GitHub Copilot CLI once before the first run: open a new terminal and run `copilot login`."
        }
        _ => "",
    }
}

fn engine_label(engine: Option<&str>) -> &'static str {
    match engine {
        None => "Ronin's built-in engine, with the model",
        Some("claude_code") => "Claude Code, with your Claude login",
        Some("codex") => "Codex CLI",
        Some("gemini") => "Gemini CLI",
        Some("copilot") => "GitHub Copilot CLI, with your Copilot login",
        Some("aider") => "Aider",
        Some(_) => "a coding agent",
    }
}

fn describe(d: &Detected, c: &Choices, line: Line) -> (&'static str, String) {
    match line {
        Line::Path => {
            let where_ = if Some(&c.path) == d.user_config.as_ref() {
                "for you, from any folder"
            } else {
                "here"
            };
            ("Config", format!("{where_}: {}", c.path.display()))
        }
        Line::Model => (
            "Model",
            match &c.provider {
                Provider::OpenAi { model } => format!("OpenAI, {model}"),
                Provider::Anthropic { model } => format!("Claude, {model}"),
                Provider::Compatible { url, model } if url == OLLAMA_URL => {
                    format!("Ollama on this computer, {model} (free, no key)")
                }
                Provider::Compatible { url, model } => format!("{url}, {model}"),
            },
        ),
        Line::Tickets => (
            "Tickets",
            match &c.tracker {
                Tracker::None => "none yet (type 3 to pick GitHub, Jira, Azure DevOps or Linear)".into(),
                Tracker::GitHub { repos } => format!("GitHub Issues: {}", repos.join(", ")),
                Tracker::Jira { url, project, repo, .. } => {
                    format!("Jira {url}, project {project} -> {}", short_target(repo))
                }
                Tracker::Azure { url, project, repo } => {
                    format!("Azure DevOps {url}, project {project} -> {}", short_target(repo))
                }
                Tracker::Linear { team, repo } => format!("Linear team {team} -> {}", short_target(repo)),
            },
        ),
        Line::Engine => {
            let mut text = engine_label(c.engine).to_string();
            match c.engine.filter(|_| c.install_agent).and_then(|e| agent_install(d, e)) {
                Some(command) => text.push_str(&format!(", installed after this screen ({})", command.join(" "))),
                None if c.engine.is_none()
                    && d.claude_app
                    && !d.agents.contains(&"claude_code")
                    && d.interactive
                    && agent_install(d, "claude_code").is_some() =>
                {
                    text.push_str(" (the Claude app's Claude Code is private to the app; type 4 to install the CLI)");
                }
                None if d.agents.is_empty() && d.interactive && installable(d).next().is_some() => {
                    text.push_str(" (no coding agent found; type 4 to install one)");
                }
                None if c.engine.is_none() && d.claude_app && !d.agents.contains(&"claude_code") => {
                    text.push_str(" (the Claude app's Claude Code is private to the app; install the Claude Code CLI)");
                }
                None if d.agents.is_empty() => text.push_str(" (no coding agent found)"),
                None => {}
            }
            ("Writes code", text)
        }
        Line::Budget => ("Cost cap", format!("${} per run", dollars_shown(&c.budget))),
        Line::Triggers => (
            "",
            "Start runs from GitHub: label ronin:fix or comment /ronin fix (only you)".into(),
        ),
        Line::Slack => ("", "Draft status updates to Slack".into()),
        Line::Gitignore => (
            "",
            format!(
                "Keep .ronin/ and .env out of git ({})",
                gitignore_file(d, &c.path).unwrap_or_default().display()
            ),
        ),
        Line::Mcp => ("", "Add Ronin to Claude Code, so you can ask for it in chat".into()),
        Line::InstallGh | Line::InstallAz => {
            let cli = if line == Line::InstallGh {
                Cli::GitHub
            } else {
                Cli::Azure
            };
            let command = d
                .package_manager
                .map(|pm| pm.install_command(cli).join(" "))
                .unwrap_or_default();
            let sign_in = if line == Line::InstallGh {
                "sign in with your browser"
            } else {
                "az login in your browser"
            };
            (
                "",
                format!(
                    "Install the {} and {sign_in}: no token to paste ({command})",
                    cli.label()
                ),
            )
        }
        Line::SignInGh => ("", "Sign in to GitHub in your browser (gh auth login)".into()),
        Line::SignInAz => ("", "Sign in to Azure DevOps in your browser (az login)".into()),
    }
}

/// A credential setup needs, and how to get one when it has to ask.
struct Need {
    name: &'static str,
    label: &'static str,
    /// The page that creates one; setup opens it in the browser at a terminal.
    page: Option<String>,
    /// What to pick there, or where to go when there is no page to open.
    steps: Vec<String>,
    /// Fine to leave unset (a server that may need no key).
    optional: bool,
}

impl Need {
    fn new(name: &'static str, label: &'static str, page: Option<String>, steps: &[&str]) -> Self {
        Self {
            name,
            label,
            page,
            steps: steps.iter().map(|s| (*s).to_string()).collect(),
            optional: false,
        }
    }
}

/// Why a pasted key can't be right, before it is stored: a paste that didn't go through, or
/// another kind of key. Only the prefixes the services document are checked.
pub fn looks_wrong(name: &str, value: &str) -> Option<String> {
    if value.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return Some(
            "it has spaces or control characters, so the paste may not have gone through \
             (in some terminals, right-click pastes)"
                .into(),
        );
    }
    let (prefixes, what): (&[&str], &str) = match name {
        "github_token" => (
            &["github_pat_", "ghp_", "gho_", "ghu_", "ghs_"],
            "GitHub tokens start with github_pat_ or ghp_",
        ),
        "anthropic_api_key" => (&["sk-ant-"], "Anthropic keys start with sk-ant-"),
        "slack_bot_token" => (&["xoxb-"], "Slack bot tokens start with xoxb-"),
        _ => return None,
    };
    (!prefixes.iter().any(|p| value.starts_with(p))).then(|| what.to_string())
}

/// `text` as a URL query value.
fn query_value(text: &str) -> String {
    text.bytes()
        .map(|b| match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => (b as char).to_string(),
            _ => format!("%{b:02X}"),
        })
        .collect()
}

/// The GitHub repositories the choices use, as `owner/name`.
fn github_repos(c: &Choices) -> Vec<String> {
    match &c.tracker {
        Tracker::GitHub { repos } => repos.clone(),
        Tracker::Jira { repo, .. } | Tracker::Azure { repo, .. } | Tracker::Linear { repo, .. } => {
            repo.strip_prefix("github:").map(str::to_string).into_iter().collect()
        }
        Tracker::None => Vec::new(),
    }
}

/// GitHub's page for a new fine-grained token, with the permissions Ronin needs filled in:
/// contents and pull requests to push branches and open draft PRs, issues when the tickets are
/// GitHub Issues. GitHub can't fill in the repositories, so the steps name them.
fn github_token_need(c: &Choices) -> Need {
    let repos = github_repos(c);
    let issues = matches!(c.tracker, Tracker::GitHub { .. });
    let mut url = format!(
        "https://github.com/settings/personal-access-tokens/new?name=Ronin&description={}&expires_in=90",
        query_value("Ronin: branches, draft pull requests and issues (ronin setup)")
    );
    let owner = repos
        .first()
        .and_then(|r| r.split_once('/'))
        .map(|(o, _)| o.to_string());
    if let Some(owner) = &owner {
        url.push_str(&format!("&target_name={}", query_value(owner)));
    }
    url.push_str("&contents=write&pull_requests=write");
    if issues {
        url.push_str("&issues=write");
    }
    let mut steps = vec![
        match repos.as_slice() {
            [] => "Repository access: Only select repositories, then pick the ones Ronin works on".to_string(),
            _ => format!(
                "Repository access: Only select repositories, then pick {}",
                repos.join(", ")
            ),
        },
        format!(
            "The permissions are filled in: Contents, Pull requests{} (read and write)",
            if issues { ", Issues" } else { "" }
        ),
        "Generate token, then copy it. It lasts 90 days; `ronin secrets set github_token` replaces it".into(),
    ];
    if let Some(owner) = owner {
        steps.push(format!(
            "If {owner} is an organization, an owner may have to approve the token before it works"
        ));
    }
    Need {
        page: Some(url),
        steps,
        ..Need::new("github_token", "GitHub token", None, &[])
    }
}

/// The credentials the choices need that no sign-in covers. `gh_ok` / `az_ok`: the CLI's
/// sign-in will be used instead of a token.
fn needs(c: &Choices, gh_ok: bool, az_ok: bool) -> Vec<Need> {
    let mut out = Vec::new();
    match &c.provider {
        Provider::OpenAi { .. } => out.push(Need::new(
            "openai_api_key",
            "OpenAI API key",
            Some("https://platform.openai.com/api-keys".into()),
            &["Create new secret key, then copy it"],
        )),
        Provider::Anthropic { .. } => out.push(Need::new(
            "anthropic_api_key",
            "Anthropic API key",
            Some("https://console.anthropic.com/settings/keys".into()),
            &["Create Key, then copy it"],
        )),
        Provider::Compatible { .. } if c.provider.is_local() => {}
        Provider::Compatible { .. } => out.push(Need {
            optional: true,
            ..Need::new(
                "openai_api_key",
                "API key for that server",
                None,
                &["Ask your server's admin, or leave it empty if it needs none"],
            )
        }),
    }
    match &c.tracker {
        Tracker::Jira { cloud: true, url, .. } => out.push(Need {
            steps: vec![
                format!(
                    "Create API token (the one without scopes: Ronin talks to {url}, and scoped tokens use another address)"
                ),
                "Name it Ronin, pick an expiry (up to a year), Create, then copy it".into(),
            ],
            ..Need::new(
                "jira_token",
                "Jira API token",
                Some("https://id.atlassian.com/manage-profile/security/api-tokens".into()),
                &[],
            )
        }),
        Tracker::Jira { cloud: false, .. } => out.push(Need::new(
            "jira_token",
            "Jira personal access token",
            None,
            &["In Jira: your profile picture, Profile, Personal Access Tokens, Create token"],
        )),
        Tracker::Azure { url, .. } if !az_ok => {
            let org = url.rsplit('/').next().unwrap_or_default();
            out.push(Need {
                steps: vec![
                    format!("New Token. Organization: {org} (not \"All accessible organizations\")"),
                    "Scopes: Custom defined, then Work Items: Read".into(),
                    "Pick an expiry (your organization may cap it), Create, then copy the token".into(),
                ],
                ..Need::new(
                    "azure_devops_pat",
                    "Azure DevOps personal access token",
                    Some(format!("{url}/_usersSettings/tokens")),
                    &[],
                )
            });
        }
        Tracker::Linear { .. } => out.push(Need::new(
            "linear_api_key",
            "Linear personal API key",
            None,
            &["In Linear: Settings, Security & access, Personal API keys, New API key"],
        )),
        _ => {}
    }
    if c.needs_github() && !gh_ok {
        out.push(github_token_need(c));
    }
    if c.slack {
        out.push(Need::new(
            "slack_bot_token",
            "Slack bot token (xoxb-...)",
            None,
            &["Your Slack app's OAuth & Permissions page (api.slack.com/apps): Bot User OAuth Token"],
        ));
    }
    out
}

/// How each credential will be found, for the screen.
fn credentials(d: &Detected, c: &Choices) -> Vec<String> {
    let mut out = Vec::new();
    if c.needs_github() && !d.set_secrets.contains_key("github_token") {
        if d.gh.signed_in {
            out.push("GitHub: your GitHub CLI sign-in".to_string());
        } else if on(d, c, Line::SignInGh) {
            out.push("GitHub: the browser sign-in above, else a token is asked".into());
        }
    }
    if c.needs_azure() && !d.set_secrets.contains_key("azure_devops_pat") {
        if d.az.signed_in {
            out.push("Azure DevOps: your Azure CLI sign-in (SSO)".into());
        } else if on(d, c, Line::SignInAz) {
            out.push("Azure DevOps: the browser sign-in above, else a token is asked".into());
        }
    }
    for need in needs(
        c,
        d.gh.signed_in || on(d, c, Line::SignInGh),
        d.az.signed_in || on(d, c, Line::SignInAz),
    ) {
        match d.set_secrets.get(need.name) {
            Some(source) => out.push(format!("{}: found ({source})", need.label)),
            None if need.optional => out.push(format!("{}: asked next, if it needs one", need.label)),
            None => {
                let install = match need.name {
                    "github_token" => Some(Line::InstallGh),
                    "azure_devops_pat" => Some(Line::InstallAz),
                    _ => None,
                };
                let shown = lines(d, c);
                match install.and_then(|l| shown.iter().position(|s| *s == l)) {
                    Some(i) => out.push(format!(
                        "{}: asked next, or tick {} to sign in with your browser instead",
                        need.label,
                        i + 1
                    )),
                    None => out.push(format!("{}: asked next", need.label)),
                }
            }
        }
    }
    out
}

fn screen(d: &Detected, c: &Choices) -> String {
    let mut s = String::from("\nRonin setup");
    let id = &d.identity;
    let who = match (&id.os_user, &id.host) {
        (Some(user), Some(host)) => Some(format!("{user} on {host}")),
        (Some(one), None) | (None, Some(one)) => Some(one.clone()),
        (None, None) => None,
    };
    let git_id = match (&id.name, &id.email) {
        (Some(name), Some(email)) => Some(format!("{name} <{email}>")),
        (Some(one), None) | (None, Some(one)) => Some(one.clone()),
        (None, None) => None,
    };
    match (who, git_id) {
        (Some(who), Some(git_id)) => s.push_str(&format!(" for {who}, git: {git_id}")),
        (Some(one), None) | (None, Some(one)) => s.push_str(&format!(" for {one}")),
        (None, None) => {}
    }
    let mut found = Vec::new();
    match &d.repo {
        Some(RepoGuess::GitHub { owner, name }) => found.push(format!("GitHub repo {owner}/{name}")),
        Some(RepoGuess::Local(_)) if d.azure_remote.is_some() => found.push("Azure Repos checkout".into()),
        Some(RepoGuess::Local(_)) => found.push("git checkout".into()),
        None => {}
    }
    for (state, label) in [(d.gh, "GitHub CLI"), (d.az, "Azure CLI")] {
        match state {
            CliState { signed_in: true, .. } => found.push(format!("{label} (signed in)")),
            CliState { installed: true, .. } => found.push(format!("{label} (not signed in)")),
            _ => {}
        }
    }
    found.extend(d.set_secrets.keys().cloned());
    for engine in &d.agents {
        found.push(
            match *engine {
                "claude_code" => "Claude Code",
                "codex" => "Codex CLI",
                "gemini" => "Gemini CLI",
                "copilot" => "Copilot CLI",
                "aider" => "Aider",
                other => other,
            }
            .to_string(),
        );
    }
    if !d.ollama.is_empty() {
        found.push(format!("Ollama ({} models)", d.ollama.len()));
    }
    if !found.is_empty() {
        s.push_str(&format!("\nFound: {}", found.join(", ")));
    }
    s.push_str("\n\n");
    for (i, line) in lines(d, c).into_iter().enumerate() {
        let (label, text) = describe(d, c, line);
        match ticked(c, line) {
            Some(on) => s.push_str(&format!("{:>3}  [{}] {text}\n", i + 1, if on { "x" } else { " " })),
            None => s.push_str(&format!("{:>3}  {label:<12} {text}\n", i + 1)),
        }
    }
    let creds = credentials(d, c);
    if creds.is_empty() {
        s.push_str("\nKeys: nothing to paste.\n");
    } else {
        s.push_str("\nKeys and sign-ins:\n");
        for line in creds {
            s.push_str(&format!("     {line}\n"));
        }
    }
    s.push_str("Drafts only: nothing is sent, posted or merged without your approval.\n");
    s
}

// ---- changing a line ---------------------------------------------------------------------------

fn repo_slug(s: &str) -> std::result::Result<String, String> {
    let s = s.trim().trim_start_matches("github:");
    let s = github_repo_of(s).map_or_else(|| s.to_string(), |(o, n)| format!("{o}/{n}"));
    let (owner, name) = s.split_once('/').ok_or("Expected owner/name, e.g. acme/api.")?;
    if part_ok(owner) && part_ok(name) {
        Ok(format!("{owner}/{name}"))
    } else {
        Err("Expected owner/name, e.g. acme/api.".into())
    }
}

fn http_url(s: &str) -> std::result::Result<String, String> {
    let s = s.trim().trim_end_matches('/');
    let rest = s
        .strip_prefix("https://")
        .or_else(|| s.strip_prefix("http://"))
        .ok_or("Expected a URL starting with https://")?;
    if rest.is_empty() || rest.contains(char::is_whitespace) {
        return Err("Expected a URL starting with https://".into());
    }
    Ok(s.to_string())
}

fn non_empty(s: &str) -> std::result::Result<String, String> {
    let s = s.trim();
    if s.is_empty() {
        Err("This one is needed.".into())
    } else {
        Ok(s.to_string())
    }
}

fn project_key(s: &str) -> std::result::Result<String, String> {
    let s = s.trim().to_ascii_uppercase();
    if !s.is_empty() && s.len() <= 32 && s.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') {
        Ok(s)
    } else {
        Err("Expected a project key, e.g. PROJ.".into())
    }
}

fn email(s: &str) -> std::result::Result<String, String> {
    let s = s.trim();
    if s.contains('@') && !s.contains(char::is_whitespace) {
        Ok(s.to_string())
    } else {
        Err("Expected an email address.".into())
    }
}

fn dollars(s: &str) -> std::result::Result<String, String> {
    match s.trim().trim_start_matches('$').parse::<f64>() {
        Ok(v) if v.is_finite() && v > 0.0 && v <= 10_000.0 => Ok(format!("{v:?}")),
        _ => Err("Expected an amount in USD, e.g. 5.".into()),
    }
}

/// A repository as the trackers' repo mapping writes it: `github:owner/name` or
/// `local_git:<path>`.
fn repo_target(s: &str, cwd: &Path) -> std::result::Result<String, String> {
    let s = s.trim();
    if s.is_empty() {
        return Err("Give owner/name for GitHub, or the path of a local git checkout.".into());
    }
    if let Some(path) = s.strip_prefix("local_git:") {
        return Ok(format!("local_git:{path}"));
    }
    if (s.contains('/') && !s.contains('\\') && !s.starts_with('.') && !s.starts_with('/') && !s.contains(':'))
        || s.starts_with("github:")
        || github_repo_of(s).is_some()
    {
        return repo_slug(s).map(|slug| format!("github:{slug}"));
    }
    let path = cwd.join(s);
    if path.join(".git").exists() {
        let path = std::path::absolute(&path).unwrap_or(path);
        Ok(local_target(&path))
    } else {
        Err(format!(
            "`{}` is not a git checkout; give owner/name for GitHub, or a checkout's path.",
            path.display()
        ))
    }
}

fn ask_repo(p: &mut dyn Prompt, d: &Detected, key: &str) -> Result<String> {
    let cwd = d.cwd.clone();
    ask_valid(
        p,
        &format!("Which repository do {key}'s tickets change? (owner/name on GitHub, or a local checkout's path)"),
        &short_target(&repo_guess(d)),
        move |a| repo_target(a, &cwd),
    )
}

fn ask_provider(p: &mut dyn Prompt, d: &Detected, current: &Provider) -> Result<Provider> {
    let mut options = vec!["OpenAI".to_string(), "Anthropic (Claude)".to_string()];
    let ollama = (!d.ollama.is_empty()).then(|| {
        options.push(format!("Ollama on this computer ({} models, free)", d.ollama.len()));
        options.len() - 1
    });
    options.push("Another OpenAI-compatible server (vLLM, LM Studio, a gateway…)".into());
    let other = options.len() - 1;
    let default = match current {
        Provider::OpenAi { .. } => 0,
        Provider::Anthropic { .. } => 1,
        Provider::Compatible { url, .. } if url == OLLAMA_URL => ollama.unwrap_or(other),
        Provider::Compatible { .. } => other,
    };
    let pick = choose(p, "Which model should Ronin think with?", &options, default)?;
    Ok(match pick {
        0 => Provider::OpenAi {
            model: ask_valid(p, "Model", "gpt-4.1", non_empty)?,
        },
        1 => Provider::Anthropic {
            model: ask_valid(p, "Model", "claude-opus-5-5", non_empty)?,
        },
        i if Some(i) == ollama => {
            let preferred = ollama_pick(&d.ollama).unwrap_or_default();
            let at = d.ollama.iter().position(|m| *m == preferred).unwrap_or(0);
            let model = if d.ollama.len() > 1 {
                d.ollama[choose(p, "Which model?", &d.ollama, at)?].clone()
            } else {
                preferred
            };
            Provider::Compatible {
                url: OLLAMA_URL.into(),
                model,
            }
        }
        _ => Provider::Compatible {
            url: ask_valid(p, "Server URL (OpenAI-compatible /v1)", OLLAMA_URL, http_url)?,
            model: ask_valid(p, "Model", "", non_empty)?,
        },
    })
}

fn ask_tracker(p: &mut dyn Prompt, d: &Detected, current: &Tracker) -> Result<Tracker> {
    let options = ["GitHub Issues", "Jira", "Azure DevOps", "Linear", "None yet"].map(String::from);
    let default = match current {
        Tracker::GitHub { .. } => 0,
        Tracker::Jira { .. } => 1,
        Tracker::Azure { .. } => 2,
        Tracker::Linear { .. } => 3,
        Tracker::None => 4,
    };
    let key = d.issue_key.clone().unwrap_or_default();
    Ok(match choose(p, "Where are your tickets?", &options, default)? {
        0 => {
            let default = match (current, &d.repo) {
                (Tracker::GitHub { repos }, _) => repos.join(","),
                (_, Some(RepoGuess::GitHub { owner, name })) => format!("{owner}/{name}"),
                _ => String::new(),
            };
            let repos = ask_valid(p, "Repositories, comma separated (owner/name)", &default, |a| {
                a.split(',')
                    .map(repo_slug)
                    .collect::<std::result::Result<Vec<_>, _>>()
                    .map(|v| v.join(","))
            })?;
            Tracker::GitHub {
                repos: repos.split(',').map(String::from).collect(),
            }
        }
        1 => {
            let guess = d
                .identity
                .email
                .as_deref()
                .and_then(jira_site_guess)
                .unwrap_or_default();
            let url = ask_valid(p, "Jira URL", &guess, http_url)?;
            let cloud = url.contains(".atlassian.net")
                || !confirm(p, "Is this a self-hosted Jira (Data Center or Server)?", false)?;
            let project = ask_valid(p, "Project key", &key, project_key)?;
            let email = if cloud {
                let default = d.identity.email.clone().unwrap_or_default();
                Some(ask_valid(p, "Your Atlassian account email", &default, email)?)
            } else {
                None
            };
            let repo = ask_repo(p, d, &project)?;
            Tracker::Jira {
                url,
                cloud,
                email,
                project,
                repo,
            }
        }
        2 => {
            let (url, project) = match &d.azure_remote {
                Some(a) => (format!("https://dev.azure.com/{}", a.org), a.project.clone()),
                None => (String::new(), String::new()),
            };
            let url = ask_valid(p, "Organization URL (https://dev.azure.com/your-org)", &url, http_url)?;
            let project = ask_valid(p, "Project", &project, non_empty)?;
            let repo = ask_repo(p, d, &project)?;
            Tracker::Azure { url, project, repo }
        }
        3 => {
            let team = ask_valid(p, "Team key", &key, project_key)?;
            let repo = ask_repo(p, d, &team)?;
            Tracker::Linear { team, repo }
        }
        _ => Tracker::None,
    })
}

/// Coding agents that aren't installed but have an install route on this machine.
fn installable(d: &Detected) -> impl Iterator<Item = &'static str> + '_ {
    ["claude_code", "codex", "gemini", "copilot"]
        .into_iter()
        .filter(|e| !d.agents.contains(e) && agent_install(d, e).is_some())
}

fn change(p: &mut dyn Prompt, d: &Detected, c: &mut Choices, line: Line, target: Option<&Path>) -> Result<()> {
    match line {
        Line::Path => match (target, &d.user_config) {
            (None, Some(user)) => {
                let local = d.cwd.join(DEFAULT_FILE);
                let options = vec![
                    format!("For you, used from any folder ({})", user.display()),
                    format!("In this folder only ({})", local.display()),
                ];
                let current = usize::from(c.path != *user);
                c.path = if choose(p, "Where should Ronin keep its config?", &options, current)? == 0 {
                    user.clone()
                } else {
                    local
                };
            }
            _ => p.say("  The config path is set by --config."),
        },
        Line::Model => c.provider = ask_provider(p, d, &c.provider)?,
        Line::Tickets => c.tracker = ask_tracker(p, d, &c.tracker)?,
        Line::Engine => {
            let found: Vec<&'static str> = ["claude_code", "codex", "gemini", "copilot", "aider"]
                .into_iter()
                .filter(|e| d.agents.contains(e))
                .collect();
            // At a terminal, agents that aren't installed can be: nothing runs until Enter.
            let install: Vec<&'static str> = if d.interactive {
                installable(d).collect()
            } else {
                Vec::new()
            };
            if d.claude_app && !found.contains(&"claude_code") {
                p.say(&format!("  {CLAUDE_APP_NOTE}"));
            }
            if found.is_empty() && install.is_empty() {
                p.say(
                    "  No coding agent found on PATH (Claude Code, Codex, Gemini CLI, Copilot CLI, Aider), so Ronin's \
                     built-in engine writes the code. Install one and rerun setup to use it.",
                );
            } else {
                let mut engines: Vec<(Option<&'static str>, bool)> = vec![(None, false)];
                engines.extend(found.iter().map(|e| (Some(*e), false)));
                engines.extend(install.iter().map(|e| (Some(*e), true)));
                let options: Vec<String> = engines
                    .iter()
                    .map(|(e, new)| match (e, new) {
                        (Some(e), true) => format!(
                            "Install {} and use it ({}): {}",
                            agent_name(e),
                            agent_needs(e),
                            agent_install(d, e).unwrap_or_default().join(" ")
                        ),
                        (e, _) => engine_label(*e).to_string(),
                    })
                    .collect();
                let current = engines
                    .iter()
                    .position(|(e, new)| *e == c.engine && *new == c.install_agent)
                    .unwrap_or(0);
                let pick = choose(
                    p,
                    "Who should write the code? Ronin checks and packages it either way.",
                    &options,
                    current,
                )?;
                (c.engine, c.install_agent) = engines[pick];
            }
        }
        Line::Budget => {
            c.budget = ask_valid(
                p,
                "Most a single run may spend, in USD",
                &dollars_shown(&c.budget),
                dollars,
            )?;
        }
        Line::Triggers => c.triggers = !c.triggers,
        Line::Slack => c.slack = !c.slack,
        Line::Gitignore => c.gitignore = !c.gitignore,
        Line::Mcp => c.mcp = !c.mcp,
        Line::InstallGh => c.install_gh = !c.install_gh,
        Line::SignInGh => c.sign_in_gh = !c.sign_in_gh,
        Line::InstallAz => c.install_az = !c.install_az,
        Line::SignInAz => c.sign_in_az = !c.sign_in_az,
    }
    Ok(())
}

/// Shows the screen until Enter accepts it.
fn review(p: &mut dyn Prompt, d: &Detected, c: &mut Choices, target: Option<&Path>) -> Result<()> {
    let mut wrong = 0;
    loop {
        p.say(&screen(d, c));
        let answer = p
            .line("Enter: set it up.  A number: change that line.  q: quit.  >")?
            .trim()
            .to_ascii_lowercase();
        let shown = lines(d, c);
        match answer.as_str() {
            "" | "y" | "yes" | "ok" => return Ok(()),
            "q" | "quit" | "exit" | "n" | "no" => return Err(RoninError::invalid_input(QUIT)),
            _ => {}
        }
        match line_number(&answer)
            .and_then(|n| n.checked_sub(1))
            .and_then(|i| shown.get(i).copied())
        {
            Some(line) => {
                wrong = 0;
                change(p, d, c, line, target)?;
            }
            None => {
                wrong += 1;
                if wrong >= MAX_TRIES {
                    return Err(give_up("the setup screen"));
                }
                p.say(&format!(
                    "  Type one line number (1 to {}) to change or tick it, Enter to accept, or q to quit.",
                    shown.len()
                ));
            }
        }
    }
}

// ---- the machine -------------------------------------------------------------------------------

/// What setup does to the machine, when you tick it. Tests fake it.
pub trait Machine {
    /// Installs a CLI with the OS package manager; whether it worked.
    fn install(&mut self, cli: Cli) -> bool;
    /// Runs the CLI's own browser sign-in, interactively; whether it worked.
    fn sign_in(&mut self, cli: Cli) -> bool;
    /// Can the CLI hand out a token now?
    fn signed_in(&mut self, cli: Cli) -> bool;
    /// `claude <args>`: registers Ronin with Claude Code.
    fn register_mcp(&mut self, args: &[String]) -> std::result::Result<(), String>;
    /// Opens an `https://` page in the default browser; whether that started.
    fn open(&mut self, url: &str) -> bool;
    /// Runs an install command (a coding agent) in this terminal; whether it worked.
    fn run_install(&mut self, command: &[&str]) -> bool;
}

/// The real machine: package managers and CLIs, run in this terminal.
pub struct System {
    package_manager: Option<PackageManager>,
}

impl System {
    pub fn new(package_manager: Option<PackageManager>) -> Self {
        Self { package_manager }
    }
}

impl Machine for System {
    fn install(&mut self, cli: Cli) -> bool {
        let Some(pm) = self.package_manager else {
            return false;
        };
        let command = pm.install_command(cli);
        eprintln!("  > {}", command.join(" "));
        std::process::Command::new(logins::program(command[0]))
            .args(&command[1..])
            .status()
            .is_ok_and(|s| s.success())
    }

    fn sign_in(&mut self, cli: Cli) -> bool {
        eprintln!("  > {} {}", cli.program(), cli.login_args().join(" "));
        std::process::Command::new(logins::program(cli.program()))
            .args(cli.login_args())
            .status()
            .is_ok_and(|s| s.success())
    }

    fn signed_in(&mut self, cli: Cli) -> bool {
        let args: &[&str] = match cli {
            Cli::GitHub => &["auth", "token"],
            Cli::Azure => &["account", "show", "--output", "none"],
        };
        std::process::Command::new(logins::program(cli.program()))
            .args(args)
            .stdin(std::process::Stdio::null())
            .output()
            .is_ok_and(|out| out.status.success() && (cli == Cli::Azure || !out.stdout.trim_ascii().is_empty()))
    }

    fn run_install(&mut self, command: &[&str]) -> bool {
        let Some((program, args)) = command.split_first() else {
            return false;
        };
        eprintln!("  > {}", command.join(" "));
        std::process::Command::new(logins::program(program))
            .args(args)
            .status()
            .is_ok_and(|s| s.success())
    }

    fn open(&mut self, url: &str) -> bool {
        // Only plain https pages, passed as one argument: never through a shell.
        if !url.starts_with("https://") || url.chars().any(|c| c.is_whitespace() || c.is_control() || c == '"') {
            return false;
        }
        let (program, args): (&str, Vec<&str>) = if cfg!(windows) {
            ("rundll32", vec!["url.dll,FileProtocolHandler", url])
        } else if cfg!(target_os = "macos") {
            ("open", vec![url])
        } else {
            ("xdg-open", vec![url])
        };
        std::process::Command::new(program)
            .args(args)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .is_ok_and(|s| s.success())
    }

    fn register_mcp(&mut self, args: &[String]) -> std::result::Result<(), String> {
        let out = std::process::Command::new(logins::program("claude"))
            .args(args)
            .stdin(std::process::Stdio::null())
            .output()
            .map_err(|e| e.to_string())?;
        let text = format!(
            "{}{}",
            String::from_utf8_lossy(&out.stderr),
            String::from_utf8_lossy(&out.stdout)
        );
        if out.status.success() || text.contains("already exists") {
            Ok(())
        } else {
            Err(text
                .lines()
                .map(str::trim)
                .find(|l| !l.is_empty())
                .unwrap_or("failed")
                .to_string())
        }
    }
}

// ---- the plan ----------------------------------------------------------------------------------

/// What `apply` will do. Built by `interview`; nothing is written before `apply`.
#[derive(Debug)]
pub struct Plan {
    pub path: PathBuf,
    /// The new config file, complete.
    pub config: String,
    /// Secrets to store in the OS keyring.
    pub secrets: Vec<(&'static str, Secret)>,
    /// A `.gitignore` to add `.ronin/` and `.env` to.
    pub gitignore: Option<PathBuf>,
    /// Secrets still missing, to set later.
    pub missing: Vec<&'static str>,
    /// Lines for "what next".
    pub next: Vec<String>,
    /// `claude …` arguments that register Ronin with Claude Code.
    pub mcp: Option<Vec<String>>,
}

/// A TOML string literal, escaped.
fn q(s: &str) -> String {
    toml::Value::String(s.to_string()).to_string()
}

fn shell_word(path: &Path) -> String {
    let s = path.display().to_string();
    if s.contains(char::is_whitespace) {
        format!("\"{s}\"")
    } else {
        s
    }
}

/// The config file for `c`. `gh_ok` / `az_ok`: use the CLI's sign-in; `triggers`: the box is
/// ticked and applies.
fn render(c: &Choices, gh_ok: bool, az_ok: bool, triggers: bool, next: &mut Vec<String>) -> String {
    let mut toml = String::from(
        "# Ronin configuration, written by `ronin setup`. Secrets are not in this file: they are in\n\
         # the OS keyring (`ronin secrets list`). Every option, commented: run `ronin init` in an\n\
         # empty folder. Relative paths are relative to this file.\n\n\
         [ronin]\ndata_dir = \".ronin\"\n",
    );
    let use_gh = gh_ok && c.needs_github();
    if use_gh {
        toml.push_str("github_cli_login = true        # github_token from your GitHub CLI sign-in\n");
    }
    toml.push_str("\n[send]\nmode = \"draft_only\"           # nothing leaves without your approval\n\n");

    match &c.provider {
        Provider::OpenAi { model } => {
            toml.push_str(&format!("[llm.openai]\nmodel = {}\n", q(model)));
            if model == "gpt-4.1" {
                toml.push_str("[llm.openai.pricing.\"gpt-4.1\"]\ninput_per_mtok = 2.0\noutput_per_mtok = 8.0\n");
            } else {
                next.push(format!(
                    "Add [llm.openai.pricing.\"{model}\"] to the config so costs and budgets count."
                ));
            }
            toml.push_str(
                "[llm.openai.pricing.\"text-embedding-3-small\"]\ninput_per_mtok = 0.02\noutput_per_mtok = 0.0\n\n",
            );
        }
        Provider::Anthropic { model } => {
            toml.push_str(&format!(
                "[llm]\nprovider = \"anthropic\"\n\n[llm.anthropic]\nmodel = {}\n",
                q(model)
            ));
            let prices = [
                ("claude-opus-5-5", 4.0, 20.0),
                ("claude-sonnet-5-5", 2.0, 10.0),
                ("claude-haiku-5-5", 0.10, 0.50),
            ];
            match prices.iter().find(|(m, _, _)| m == model) {
                Some((m, input, output)) => toml.push_str(&format!(
                    "[llm.anthropic.pricing.\"{m}\"]          # USD per million tokens; check current prices\ninput_per_mtok = {input:.2}\noutput_per_mtok = {output:.2}\n\n"
                )),
                None => {
                    toml.push('\n');
                    next.push(format!(
                        "Add [llm.anthropic.pricing.\"{model}\"] to the config so costs and budgets count."
                    ));
                }
            }
        }
        Provider::Compatible { url, model } => {
            toml.push_str(&format!(
                "[llm.openai]                   # any OpenAI-compatible server\nbase_url = {}\nmodel = {}\n",
                q(url),
                q(model)
            ));
            if c.provider.is_local() {
                toml.push_str("allow_unpriced = true          # a server on this computer costs nothing per token\n\n");
            } else {
                toml.push('\n');
                next.push(format!(
                    "Add [llm.openai.pricing.\"{model}\"] (or allow_unpriced = true for a free server) so budgets count."
                ));
            }
        }
    }
    toml.push_str("[memory]\nbackend = \"local\"\n\n[store]\nbackend = \"local\"\n\n");

    let mapping = |toml: &mut String, table: &str, key: &str, repo: &str| {
        toml.push_str(&format!(
            "[{table}.repos]\nprojects = {{ {} = {} }}\n\n",
            q(key),
            q(repo)
        ));
    };
    match &c.tracker {
        Tracker::None => {
            next.push("Add a tracker when you are ready: rerun `ronin setup`, or see `ronin init`'s template.".into());
        }
        Tracker::GitHub { repos } => toml.push_str(&format!(
            "[trackers]\ndefault = \"github\"\n\n[trackers.github]\nrepos = [{}]\n\n",
            repos.iter().map(|r| q(r)).collect::<Vec<_>>().join(", ")
        )),
        Tracker::Jira {
            url,
            cloud,
            email,
            project,
            repo,
        } => {
            toml.push_str(&format!(
                "[trackers]\ndefault = \"jira\"\n\n[trackers.jira]\nbase_url = {}\n",
                q(url)
            ));
            match (cloud, email) {
                (true, Some(email)) => toml.push_str(&format!("email = {}\n", q(email))),
                (false, _) => toml.push_str("deployment = \"data_center\"\n"),
                _ => {}
            }
            toml.push_str(&format!("default_project = {}\n", q(project)));
            mapping(&mut toml, "trackers.jira", project, repo);
        }
        Tracker::Azure { url, project, repo } => {
            toml.push_str(&format!(
                "[trackers]\ndefault = \"azure_devops\"\n\n[trackers.azure_devops]\norg_url = {}\nproject = {}\n",
                q(url),
                q(project)
            ));
            if az_ok {
                toml.push_str("auth = \"azure_cli\"             # your Azure CLI sign-in (az login)\n");
            }
            mapping(&mut toml, "trackers.azure_devops", project, repo);
        }
        Tracker::Linear { team, repo } => {
            toml.push_str(&format!(
                "[trackers]\ndefault = \"linear\"\n\n[trackers.linear]\nteam = {}\n",
                q(team)
            ));
            mapping(&mut toml, "trackers.linear", team, repo);
        }
    }

    toml.push_str("[scm.local]\nworkspace = \".ronin/workspace\"\nbranch_prefix = \"ronin/\"\n\n");
    if c.needs_github() {
        toml.push_str("[scm.github]                   # draft pull requests\n\n");
    }
    toml.push_str(&format!(
        "[budget]                       # per run\nmax_cost = {}\n\n",
        c.budget
    ));
    if let Some(name) = c.engine {
        toml.push_str(&format!(
            "[modes.development]\nengine = \"{name}\"\n\n[agents.{name}]\n"
        ));
        match name {
            "claude_code" => toml.push_str("auth = \"login\"               # your Claude login on this machine\n\n"),
            "aider" => toml.push_str(if matches!(c.provider, Provider::Anthropic { .. }) {
                "keys = [\"anthropic\"]\n\n"
            } else {
                "keys = [\"openai\"]\n\n"
            }),
            _ => toml.push('\n'),
        }
    }
    if c.slack {
        toml.push_str("[comm.slack]\n\n");
        next.push("Status updates go to Slack with `--reply-to slack:#channel`; each waits for your approval.".into());
    }
    if triggers {
        toml.push_str(
            "[triggers]                     # only you (the token's owner) may trigger runs\nmax_runs_per_hour = 4\n\n[triggers.github]\n\n",
        );
        next.push("`ronin serve` picks up `ronin:fix` labels and `/ronin fix` comments (docs/triggers.md).".into());
    }
    // Sections end with a blank line; the file ends with one newline.
    toml.truncate(toml.trim_end().len());
    toml.push('\n');
    toml
}

/// Setup, from the screen to the plan: shows the proposal (unless `yes`), runs the installs and
/// sign-ins you ticked, asks for what is still missing and builds the config. Writes nothing.
pub fn interview(
    p: &mut dyn Prompt,
    m: &mut dyn Machine,
    d: &Detected,
    target: Option<&Path>,
    yes: bool,
) -> Result<Plan> {
    let mut c = propose(d, target);
    if yes {
        p.say(&screen(d, &c));
    } else {
        review(p, d, &mut c, target)?;
    }
    if c.path.exists() {
        if yes {
            return Err(RoninError::invalid_input(format!(
                "{} exists; run `ronin setup` without --yes to replace it. Nothing was written",
                c.path.display()
            )));
        }
        if !confirm(p, &format!("{} exists. Replace it?", c.path.display()), false)? {
            return Err(RoninError::invalid_input(format!(
                "kept {}; nothing was written",
                c.path.display()
            )));
        }
    }

    // Installs and sign-ins: only what is ticked, and only at a terminal.
    let mut gh = d.gh;
    let mut az = d.az;
    for (install, sign_in, cli, state) in [
        (Line::InstallGh, Line::SignInGh, Cli::GitHub, &mut gh),
        (Line::InstallAz, Line::SignInAz, Cli::Azure, &mut az),
    ] {
        if on(d, &c, install) {
            p.say(&format!("\nInstalling the {}…", cli.label()));
            state.installed = m.install(cli);
            if !state.installed {
                p.say("  The install did not finish; setup goes on without it.");
            }
        }
        if on(d, &c, sign_in) && state.installed {
            p.say(&format!(
                "\nSigning in with the {} (it opens your browser)…",
                cli.label()
            ));
            state.signed_in = m.sign_in(cli) && m.signed_in(cli);
            if !state.signed_in {
                p.say("  The sign-in did not finish; setup asks for a token instead.");
            }
        }
    }

    // The coding agent picked on line 4, when it isn't installed yet.
    let mut agent_note = None;
    if let Some(engine) = c.engine.filter(|_| c.install_agent && d.interactive)
        && let Some(command) = agent_install(d, engine)
    {
        p.say(&format!("\nInstalling {}…", agent_name(engine)));
        if m.run_install(command) {
            agent_note = Some(agent_sign_in(engine).to_string());
        } else {
            p.say("  The install did not finish; Ronin's built-in engine writes the code.");
            c.engine = None;
        }
    }

    // Credentials nothing else covers.
    let mut secrets = Vec::new();
    let mut missing = Vec::new();
    for need in needs(&c, gh.signed_in, az.signed_in) {
        if d.set_secrets.contains_key(need.name) {
            continue;
        }
        if yes {
            if !need.optional {
                missing.push(need.name);
            }
            continue;
        }
        let mut text = format!("\n{}:", need.label);
        if let Some(page) = &need.page {
            // At a terminal the page opens in the browser you are signed in to; else it is shown.
            if d.interactive && m.open(page) {
                text.push_str(&format!("\n  Opened in your browser: {page}"));
            } else {
                text.push_str(&format!("\n  Create one at {page}"));
            }
        }
        for (i, step) in need.steps.iter().enumerate() {
            text.push_str(&format!("\n  {}. {step}", i + 1));
        }
        p.say(&text);
        let mut value = String::new();
        for _ in 0..3 {
            value = p.hidden(&format!(
                "Paste it (hidden; kept in the OS keyring; Enter to set it later; {}):",
                need.name
            ))?;
            match looks_wrong(need.name, &value).filter(|_| !value.is_empty()) {
                Some(why) => {
                    p.say(&format!(
                        "  That doesn't look right: {why}. Paste it again, or press Enter to set it later."
                    ));
                    value.clear();
                }
                None => break,
            }
        }
        if !value.is_empty() {
            secrets.push((need.name, Secret::new(value)));
        } else if !need.optional {
            missing.push(need.name);
        }
    }

    let mut next: Vec<String> = agent_note.into_iter().collect();
    let config = render(&c, gh.signed_in, az.signed_in, on(d, &c, Line::Triggers), &mut next);
    let config_args: Vec<String> = if Some(&c.path) == d.user_config.as_ref() {
        Vec::new()
    } else {
        vec![
            "--config".into(),
            std::path::absolute(&c.path)
                .unwrap_or_else(|_| c.path.clone())
                .display()
                .to_string(),
        ]
    };
    let mcp = on(d, &c, Line::Mcp).then(|| mcp_add_args(&d.exe, &config_args));
    if mcp.is_none() && d.agents.contains(&"claude_code") {
        let config_arg: String = config_args
            .iter()
            .map(|a| format!(" {}", shell_word(Path::new(a))))
            .collect();
        next.push(format!(
            "Use Ronin from Claude Code: claude mcp add ronin -- ronin{config_arg} mcp"
        ));
    }
    let gitignore = if on(d, &c, Line::Gitignore) {
        gitignore_file(d, &c.path)
    } else {
        None
    };
    Ok(Plan {
        path: c.path,
        config,
        secrets,
        gitignore,
        missing,
        next,
        mcp,
    })
}

/// `claude …` arguments that add Ronin to Claude Code for every project (user scope), running
/// `exe` with `config_args` (empty for the per-user config).
pub fn mcp_add_args(exe: &Path, config_args: &[String]) -> Vec<String> {
    let mut args: Vec<String> = ["mcp", "add", "--scope", "user", "ronin", "--"]
        .map(String::from)
        .to_vec();
    args.push(exe.display().to_string());
    args.extend(config_args.iter().cloned());
    args.push("mcp".into());
    args
}

/// "Check the connections now?" after `apply`.
pub fn confirm_check(p: &mut dyn Prompt) -> Result<bool> {
    match confirm(p, "\nCheck the connections now?", true) {
        Ok(yes) => Ok(yes),
        // Piped answers that stop here mean: no check.
        Err(_) => Ok(false),
    }
}

/// What `apply` did.
#[derive(Debug, serde::Serialize)]
pub struct Applied {
    pub config: PathBuf,
    pub data_dir: PathBuf,
    pub stored: Vec<&'static str>,
    /// Secrets that could not be stored, with why (no keyring on this machine).
    pub not_stored: Vec<(&'static str, String)>,
    pub missing: Vec<&'static str>,
    pub gitignore: Option<PathBuf>,
    /// Registering with Claude Code: `Ok` or why it failed; `None` when not asked.
    pub mcp: Option<std::result::Result<(), String>>,
}

/// Writes the config, creates the data directory, stores the secrets, updates `.gitignore` and
/// registers Ronin with Claude Code when ticked.
pub async fn apply(plan: Plan, secrets: &Secrets, m: &mut dyn Machine) -> Result<Applied> {
    crate::config::parse(&plan.config)
        .map_err(|e| RoninError::Other(format!("setup built an invalid config (a bug): {e}")))?;
    if let Some(dir) = plan.path.parent().filter(|d| !d.as_os_str().is_empty()) {
        std::fs::create_dir_all(dir)?;
    }
    std::fs::write(&plan.path, &plan.config)?;
    let root = plan.path.parent().map(Path::to_path_buf).unwrap_or_default();
    let data_dir = root.join(".ronin");
    std::fs::create_dir_all(&data_dir)?;
    let mut stored = Vec::new();
    let mut not_stored = Vec::new();
    for (name, value) in &plan.secrets {
        match secrets.set(name, value).await {
            Ok(()) => stored.push(*name),
            Err(e) => not_stored.push((*name, e.to_string())),
        }
    }
    if let Some(file) = &plan.gitignore {
        let current = std::fs::read_to_string(file).unwrap_or_default();
        let have: Vec<&str> = current.lines().map(str::trim).collect();
        let mut add = String::new();
        for entry in [".ronin/", ".env"] {
            if !have.contains(&entry) && !have.contains(&entry.trim_end_matches('/')) {
                add.push_str(entry);
                add.push('\n');
            }
        }
        if !add.is_empty() {
            let sep = if current.is_empty() || current.ends_with('\n') {
                ""
            } else {
                "\n"
            };
            std::fs::write(file, format!("{current}{sep}{add}"))?;
        }
    }
    let mcp = plan.mcp.as_ref().map(|args| m.register_mcp(args));
    Ok(Applied {
        config: plan.path,
        data_dir,
        stored,
        not_stored,
        missing: plan.missing,
        gitignore: plan.gitignore,
        mcp,
    })
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;

    use super::*;
    use crate::config::parse;

    struct Script {
        answers: VecDeque<String>,
        said: String,
    }

    impl Script {
        fn new(answers: &[&str]) -> Self {
            Self {
                answers: answers.iter().map(|a| (*a).to_string()).collect(),
                said: String::new(),
            }
        }
    }

    impl Prompt for Script {
        fn line(&mut self, question: &str) -> Result<String> {
            self.said.push_str(question);
            self.said.push('\n');
            self.answers.pop_front().ok_or_else(cancelled)
        }
        fn hidden(&mut self, question: &str) -> Result<String> {
            self.line(question)
        }
        fn say(&mut self, text: &str) {
            self.said.push_str(text);
            self.said.push('\n');
        }
    }

    /// A machine where installs and sign-ins succeed or fail as told, and nothing runs.
    #[derive(Default)]
    struct Fake {
        works: bool,
        installs: Vec<Cli>,
        sign_ins: Vec<Cli>,
        mcp: Vec<Vec<String>>,
        opened: Vec<String>,
        ran: Vec<String>,
    }

    impl Machine for Fake {
        fn install(&mut self, cli: Cli) -> bool {
            self.installs.push(cli);
            self.works
        }
        fn sign_in(&mut self, cli: Cli) -> bool {
            self.sign_ins.push(cli);
            self.works
        }
        fn signed_in(&mut self, _cli: Cli) -> bool {
            self.works
        }
        fn register_mcp(&mut self, args: &[String]) -> std::result::Result<(), String> {
            self.mcp.push(args.to_vec());
            Ok(())
        }
        fn open(&mut self, url: &str) -> bool {
            self.opened.push(url.to_string());
            true
        }
        fn run_install(&mut self, command: &[&str]) -> bool {
            self.ran.push(command.join(" "));
            self.works
        }
    }

    #[test]
    fn found_leaves_out_the_email_and_the_computer_name() {
        let mut d = detected(None, &["copilot"]);
        d.identity = Identity {
            name: Some("Asha".into()),
            email: Some("asha@example.com".into()),
            os_user: Some("asha".into()),
            host: Some("ASHA-PC".into()),
        };
        d.set_secrets.insert("github_token".into(), "OS keyring".into());
        let json = serde_json::to_string(&Found::from(&d)).unwrap();
        assert!(json.contains(r#""agents":["copilot"]"#), "{json}");
        assert!(json.contains(r#""github_token":"OS keyring""#), "{json}");
        assert!(
            !json.contains("asha@example.com") && !json.contains("ASHA-PC"),
            "{json}"
        );
    }

    fn detected(repo: Option<RepoGuess>, agents: &[&'static str]) -> Detected {
        let cwd = std::env::temp_dir().join("ronin-setup-test");
        Detected {
            cwd: cwd.clone(),
            user_config: Some(cwd.join("user").join("config.toml")),
            repo,
            agents: agents.to_vec(),
            exe: PathBuf::from("/opt/ronin/ronin"),
            ..Detected::default()
        }
    }

    fn github() -> Option<RepoGuess> {
        Some(RepoGuess::GitHub {
            owner: "you".into(),
            name: "project".into(),
        })
    }

    fn run(d: &Detected, answers: &[&str]) -> (Plan, Script) {
        let mut p = Script::new(answers);
        let plan =
            interview(&mut p, &mut Fake::default(), d, None, false).unwrap_or_else(|e| panic!("{e}\n---\n{}", p.said));
        (plan, p)
    }

    fn names(plan: &Plan) -> Vec<&'static str> {
        plan.secrets.iter().map(|(n, _)| *n).collect()
    }

    #[test]
    fn remotes_are_recognised() {
        for url in [
            "https://github.com/acme/api.git",
            "https://github.com/acme/api",
            "git@github.com:acme/api.git",
            "ssh://git@github.com/acme/api/",
        ] {
            assert_eq!(github_repo_of(url), Some(("acme".into(), "api".into())), "{url}");
        }
        for url in [
            "https://gitlab.com/acme/api",
            "git@github.com:acme",
            "https://github.com/../x",
            "",
        ] {
            assert_eq!(github_repo_of(url), None, "{url}");
        }
        let azure = |org: &str, project: &str| {
            Some(AzureRemote {
                org: org.into(),
                project: project.into(),
            })
        };
        assert_eq!(
            azure_repo_of("https://dev.azure.com/acme/Platform/_git/api"),
            azure("acme", "Platform")
        );
        assert_eq!(
            azure_repo_of("https://acme@dev.azure.com/acme/My%20Project/_git/api"),
            azure("acme", "My Project")
        );
        assert_eq!(
            azure_repo_of("git@ssh.dev.azure.com:v3/acme/Platform/api"),
            azure("acme", "Platform")
        );
        assert_eq!(
            azure_repo_of("https://acme.visualstudio.com/Platform/_git/api"),
            azure("acme", "Platform")
        );
        assert_eq!(
            azure_repo_of("https://acme.visualstudio.com/DefaultCollection/Platform/_git/api"),
            azure("acme", "Platform")
        );
        assert_eq!(azure_repo_of("https://github.com/acme/api"), None);
    }

    #[test]
    fn guesses_from_commits_and_email() {
        assert_eq!(
            issue_key_of("PROJ-12 fix login\nPROJ-13: tests\nmerge ENG-1\nfeature/PROJ-14-x\nUTF-8 cleanup"),
            Some("PROJ".into())
        );
        assert_eq!(issue_key_of("one ENG-1 only"), None);
        assert_eq!(
            jira_site_guess("you@acme.com").as_deref(),
            Some("https://acme.atlassian.net")
        );
        assert_eq!(
            jira_site_guess("you@eng.acme.co.uk").as_deref(),
            Some("https://acme.atlassian.net")
        );
        assert_eq!(jira_site_guess("you@gmail.com"), None);
        assert_eq!(jira_site_guess("nonsense"), None);
    }

    #[test]
    fn ollama_tags_are_read() {
        let response = b"HTTP/1.0 200 OK\r\nContent-Type: application/json\r\n\r\n{\"models\":[{\"name\":\"qwen2.5:7b\"},{\"name\":\"nomic-embed-text:latest\"},{\"name\":\"qwen2.5-coder:14b\"}]}";
        let models = ollama_tags(response);
        assert_eq!(models, vec!["qwen2.5:7b".to_string(), "qwen2.5-coder:14b".into()]);
        assert_eq!(ollama_pick(&models).as_deref(), Some("qwen2.5-coder:14b"));
        assert!(ollama_tags(b"garbage").is_empty());
    }

    #[test]
    fn the_user_config_lives_in_the_platform_config_dir() {
        let env = |pairs: &'static [(&'static str, &'static str)]| {
            move |k: &str| pairs.iter().find(|(n, _)| *n == k).map(|(_, v)| (*v).to_string())
        };
        let found = user_config_file(env(&[
            ("APPDATA", "C:/Users/you/AppData/Roaming"),
            ("HOME", "/home/you"),
            ("XDG_CONFIG_HOME", "/home/you/.cfg"),
        ]))
        .unwrap();
        let expected = if cfg!(windows) {
            "C:/Users/you/AppData/Roaming"
        } else if cfg!(target_os = "macos") {
            "/home/you/Library/Application Support"
        } else {
            "/home/you/.cfg"
        };
        assert_eq!(found, PathBuf::from(expected).join("ronin").join("config.toml"));
        assert_eq!(user_config_file(env(&[])), None);
    }

    /// The one-click path: a GitHub checkout, the GitHub CLI signed in, a Claude key in the
    /// environment and Claude Code installed. One Enter, nothing to paste.
    #[test]
    fn one_enter_when_everything_is_found() {
        let mut d = detected(github(), &["claude_code"]);
        d.gh = CliState {
            installed: true,
            signed_in: true,
        };
        d.set_secrets
            .insert("anthropic_api_key".into(), "environment (ANTHROPIC_API_KEY)".into());
        d.identity = Identity {
            name: Some("You".into()),
            email: Some("you@acme.test".into()),
            os_user: Some("you".into()),
            host: Some("DESK-1".into()),
        };
        let (plan, p) = run(&d, &[""]);
        assert!(
            p.said.contains("for you on DESK-1, git: You <you@acme.test>"),
            "{}",
            p.said
        );
        assert!(p.said.contains("GitHub: your GitHub CLI sign-in"), "{}", p.said);
        assert_eq!(plan.path, d.user_config.clone().unwrap());
        let config = parse(&plan.config).unwrap_or_else(|e| panic!("{e}\n{}", plan.config));
        assert!(config.ronin.github_cli_login);
        assert_eq!(config.llm.anthropic.as_ref().unwrap().model, "claude-opus-5-5");
        assert_eq!(
            config.trackers.github.as_ref().unwrap().repos,
            vec!["you/project".to_string()]
        );
        assert!(config.scm.github.is_some(), "draft PRs need the GitHub SCM");
        assert_eq!(config.send.mode, ronin_core::policy::SendPolicy::DraftOnly);
        assert!(config.triggers.github.is_some());
        assert_eq!(config.budget.max_cost, Some(ronin_core::budget::Usd::from_dollars(5.0)));
        assert_eq!(config.modes.development.engine.as_deref(), Some("claude_code"));
        assert!(plan.secrets.is_empty() && plan.missing.is_empty(), "nothing asked");
        assert_eq!(
            plan.mcp.clone().unwrap(),
            [
                "mcp",
                "add",
                "--scope",
                "user",
                "ronin",
                "--",
                "/opt/ronin/ronin",
                "mcp"
            ]
            .map(String::from)
        );
    }

    /// Nothing signed in and no keys: the keys are asked after one Enter, with where to get them.
    #[test]
    fn missing_keys_are_asked_after_the_screen() {
        let d = detected(github(), &[]);
        let (plan, p) = run(&d, &["", "sk-test-openai-key", "ghp_testtoken"]);
        assert!(p.said.contains("https://platform.openai.com/api-keys"));
        assert!(
            p.said
                .contains("https://github.com/settings/personal-access-tokens/new")
        );
        let config = parse(&plan.config).unwrap_or_else(|e| panic!("{e}\n{}", plan.config));
        assert!(!config.ronin.github_cli_login);
        assert_eq!(config.llm.openai.as_ref().unwrap().model, "gpt-4.1");
        assert!(config.modes.development.engine.is_none());
        assert_eq!(names(&plan), vec!["openai_api_key", "github_token"]);
        assert!(
            !plan.config.contains("sk-test") && !plan.config.contains("ghp_"),
            "no secret in the file"
        );
        assert!(plan.mcp.is_none());
    }

    /// At a terminal, each key's page opens in the browser with what Ronin needs filled in, and
    /// the steps say what to pick there. Piped, the page is shown and nothing opens.
    #[test]
    fn key_pages_open_with_the_permissions_filled_in() {
        let mut d = detected(github(), &[]);
        d.interactive = true;
        let mut m = Fake::default();
        let mut p = Script::new(&["", "sk-test-openai-key", "github_pat_test"]);
        let plan = interview(&mut p, &mut m, &d, None, false).unwrap();
        assert_eq!(names(&plan), vec!["openai_api_key", "github_token"]);
        assert_eq!(m.opened.len(), 2, "{:?}", m.opened);
        assert_eq!(m.opened[0], "https://platform.openai.com/api-keys");
        let gh = &m.opened[1];
        assert!(
            gh.starts_with("https://github.com/settings/personal-access-tokens/new?name=Ronin&"),
            "{gh}"
        );
        for part in [
            "&target_name=you",
            "&contents=write",
            "&pull_requests=write",
            "&issues=write",
            "&expires_in=90",
        ] {
            assert!(gh.contains(part), "{part} in {gh}");
        }
        assert!(
            !gh.contains(' ') && gh.contains("description=Ronin%3A%20branches"),
            "{gh}"
        );
        assert!(p.said.contains(&format!("Opened in your browser: {gh}")), "{}", p.said);
        assert!(
            p.said
                .contains("1. Repository access: Only select repositories, then pick you/project"),
            "{}",
            p.said
        );
        assert!(p.said.contains("Contents, Pull requests, Issues (read and write)"));

        // Piped: shown, not opened.
        d.interactive = false;
        let mut m = Fake::default();
        let mut p = Script::new(&["", "", ""]);
        interview(&mut p, &mut m, &d, None, false).unwrap();
        assert!(m.opened.is_empty());
        assert!(
            p.said
                .contains("Create one at https://github.com/settings/personal-access-tokens/new?")
        );
    }

    /// Azure DevOps without the Azure CLI, and Jira: the token pages and what to pick there.
    #[test]
    fn azure_and_jira_token_steps() {
        let root = std::env::temp_dir().join("ronin-setup-azure");
        let mut d = detected(Some(RepoGuess::Local(root.clone())), &[]);
        d.git_root = Some(root);
        d.azure_remote = Some(AzureRemote {
            org: "acme".into(),
            project: "Platform".into(),
        });
        let c = propose(&d, None);
        let ado = needs(&c, false, false)
            .into_iter()
            .find(|n| n.name == "azure_devops_pat")
            .unwrap();
        assert_eq!(
            ado.page.as_deref(),
            Some("https://dev.azure.com/acme/_usersSettings/tokens")
        );
        assert!(ado.steps[0].contains("Organization: acme"), "{:?}", ado.steps);
        assert!(ado.steps[1].contains("Work Items: Read"), "{:?}", ado.steps);
        assert!(
            needs(&c, false, true).iter().all(|n| n.name != "azure_devops_pat"),
            "az covers it"
        );

        let c = Choices {
            tracker: Tracker::Jira {
                url: "https://acme.atlassian.net".into(),
                cloud: true,
                email: Some("you@acme.com".into()),
                project: "PROJ".into(),
                repo: "github:acme/api".into(),
            },
            ..c
        };
        let all = needs(&c, false, false);
        let jira = all.iter().find(|n| n.name == "jira_token").unwrap();
        assert_eq!(
            jira.page.as_deref(),
            Some("https://id.atlassian.com/manage-profile/security/api-tokens")
        );
        assert!(
            jira.steps[0].starts_with("Create API token (the one without scopes"),
            "{:?}",
            jira.steps
        );
        let gh = all.iter().find(|n| n.name == "github_token").unwrap();
        let page = gh.page.as_deref().unwrap();
        assert!(
            page.contains("&target_name=acme") && !page.contains("issues="),
            "{page}"
        );
        assert!(gh.steps[0].ends_with("pick acme/api"), "{:?}", gh.steps);
    }

    /// No coding agent found: at a terminal, line 4 offers to install one with the documented
    /// command for this machine. It runs after the screen; the sign-in is a next step. A failed
    /// install falls back to the built-in engine. Piped, nothing is offered.
    #[test]
    fn line_4_offers_to_install_a_coding_agent() {
        let mut d = detected(github(), &[]);
        d.interactive = true;
        d.package_manager = Some(PackageManager::Winget);
        d.npm = true;
        d.set_secrets.insert("openai_api_key".into(), "OS keyring".into());
        d.set_secrets.insert("github_token".into(), "OS keyring".into());
        let mut m = Fake {
            works: true,
            ..Fake::default()
        };
        let mut p = Script::new(&["4", "2", ""]);
        let plan = interview(&mut p, &mut m, &d, None, false).unwrap_or_else(|e| panic!("{e}\n{}", p.said));
        assert!(
            p.said.contains("(no coding agent found; type 4 to install one)"),
            "{}",
            p.said
        );
        assert!(
            p.said.contains(
                "2) Install Claude Code and use it (needs a paid Claude plan or an Anthropic API key): winget install --id Anthropic.ClaudeCode --exact"
            ),
            "{}",
            p.said
        );
        assert!(p.said.contains(
            "3) Install Codex CLI and use it (needs a ChatGPT plan or an OpenAI API key): npm install -g @openai/codex"
        ));
        assert!(p.said.contains(
            "4) Install Gemini CLI and use it (Google sign-in; has a free tier): npm install -g @google/gemini-cli"
        ));
        assert!(p.said.contains(
            "5) Install GitHub Copilot CLI and use it (needs a GitHub Copilot plan and Node.js 22 or later): npm install -g @github/copilot"
        ));
        assert!(p.said.contains("Claude Code, with your Claude login, installed after this screen (winget install --id Anthropic.ClaudeCode --exact)"));
        assert_eq!(m.ran, vec!["winget install --id Anthropic.ClaudeCode --exact"]);
        let config = parse(&plan.config).unwrap_or_else(|e| panic!("{e}\n{}", plan.config));
        assert_eq!(config.modes.development.engine.as_deref(), Some("claude_code"));
        assert!(plan.next.iter().any(|n| n.contains("run `claude`")), "{:?}", plan.next);

        // The install fails: the built-in engine, and no sign-in step.
        let mut m = Fake::default();
        let mut p = Script::new(&["4", "4", ""]);
        let plan = interview(&mut p, &mut m, &d, None, false).unwrap();
        assert_eq!(m.ran, vec!["npm install -g @google/gemini-cli"]);
        assert!(
            p.said
                .contains("The install did not finish; Ronin's built-in engine writes the code.")
        );
        assert!(parse(&plan.config).unwrap().modes.development.engine.is_none());
        assert!(!plan.next.iter().any(|n| n.contains("gemini")), "{:?}", plan.next);

        // Copilot CLI: npm, then its own login as the next step.
        let mut m = Fake {
            works: true,
            ..Fake::default()
        };
        let mut p = Script::new(&["4", "5", ""]);
        let plan = interview(&mut p, &mut m, &d, None, false).unwrap();
        assert_eq!(m.ran, vec!["npm install -g @github/copilot"]);
        let config = parse(&plan.config).unwrap_or_else(|e| panic!("{e}\n{}", plan.config));
        assert_eq!(config.modes.development.engine.as_deref(), Some("copilot"));
        assert!(config.agents.copilot.is_some());
        assert!(
            plan.next.iter().any(|n| n.contains("`copilot login`")),
            "{:?}",
            plan.next
        );

        // No package manager and no npm, or no terminal: nothing to offer.
        for (interactive, npm, pm) in [(true, false, None), (false, true, Some(PackageManager::Winget))] {
            d.interactive = interactive;
            d.npm = npm;
            d.package_manager = pm;
            let mut m = Fake::default();
            let mut p = Script::new(&["4", ""]);
            interview(&mut p, &mut m, &d, None, false).unwrap();
            assert!(p.said.contains("Install one and rerun setup to use it."), "{}", p.said);
            assert!(m.ran.is_empty());
        }
    }

    /// The Claude desktop app's own Claude Code is recognised, explained on line 4, and the CLI
    /// is offered instead of it.
    #[test]
    fn the_claude_apps_private_claude_code_is_explained() {
        let base = std::env::temp_dir().join(format!("ronin-claude-app-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        assert!(!claude_app_found(Some(&base)) && !claude_app_found(None));
        std::fs::create_dir_all(base.join("Claude-Data").join("claude_abc123").join("logs")).unwrap();
        assert!(!claude_app_found(Some(&base)), "no claude-code folder");
        std::fs::create_dir_all(
            base.join("Claude-Data")
                .join("claude_abc123")
                .join("claude-code")
                .join("2.1.335"),
        )
        .unwrap();
        assert!(claude_app_found(Some(&base)));
        let _ = std::fs::remove_dir_all(&base);

        let mut d = detected(github(), &[]);
        d.claude_app = true;
        d.interactive = true;
        d.package_manager = Some(PackageManager::Winget);
        d.set_secrets.insert("openai_api_key".into(), "OS keyring".into());
        d.set_secrets.insert("github_token".into(), "OS keyring".into());
        let mut m = Fake::default();
        let mut p = Script::new(&["4", "1", ""]);
        interview(&mut p, &mut m, &d, None, false).unwrap();
        assert!(
            p.said
                .contains("(the Claude app's Claude Code is private to the app; type 4 to install the CLI)"),
            "{}",
            p.said
        );
        assert!(
            p.said
                .contains("The Claude app has its own Claude Code, but it is private to the app")
        );
        assert!(p.said.contains("2) Install Claude Code and use it"));

        // Piped: no install offer, but the line still says why Claude isn't used.
        d.interactive = false;
        let mut p = Script::new(&[""]);
        interview(&mut p, &mut Fake::default(), &d, None, false).unwrap();
        assert!(
            p.said
                .contains("(the Claude app's Claude Code is private to the app; install the Claude Code CLI)")
        );
    }

    /// A paste that didn't go through, or the wrong kind of key, is asked again, not stored.
    #[test]
    fn pasted_keys_that_cannot_be_right_are_asked_again() {
        assert!(looks_wrong("github_token", "github_pat_11ABC").is_none());
        assert!(looks_wrong("github_token", "ghp_abc").is_none());
        assert!(
            looks_wrong("github_token", "\u{16}")
                .unwrap()
                .contains("control characters")
        );
        assert!(
            looks_wrong("github_token", "sk-ant-abc")
                .unwrap()
                .contains("github_pat_")
        );
        assert!(looks_wrong("github_token", "ghp_ab cd").is_some());
        assert!(looks_wrong("anthropic_api_key", "sk-proj-abc").is_some());
        assert!(
            looks_wrong("jira_token", "ATATT3xFfGF0").is_none(),
            "no documented prefix: not checked"
        );

        let d = detected(github(), &[]);
        let (plan, p) = run(&d, &["", "sk-test-openai-key", "\u{16}", "my-password", "ghp_good"]);
        assert_eq!(names(&plan), vec!["openai_api_key", "github_token"]);
        assert_eq!(plan.secrets[1].1.expose(), "ghp_good");
        assert_eq!(p.said.matches("That doesn't look right").count(), 2, "{}", p.said);

        // Three wrong pastes: set it later, not stored.
        let (plan, _) = run(&d, &["", "sk-test-openai-key", "x y", "nope", "still-no"]);
        assert_eq!(names(&plan), vec!["openai_api_key"]);
        assert_eq!(plan.missing, vec!["github_token"]);
    }

    /// Screen answers with words around the number still pick the line; two numbers don't.
    #[test]
    fn line_numbers_are_read_loosely() {
        for (answer, want) in [
            ("8", Some(8)),
            ("a 8", Some(8)),
            ("tick 8", Some(8)),
            ("#8", Some(8)),
            ("8.", Some(8)),
            (" 12 ", Some(12)),
            ("6 8", None),
            ("abc", None),
            ("", None),
        ] {
            assert_eq!(line_number(answer), want, "{answer:?}");
        }
        // On the screen: "a 7" ticks Slack (line 7 with triggers shown), then Enter.
        let mut d = detected(github(), &[]);
        d.set_secrets.insert("openai_api_key".into(), "OS keyring".into());
        d.set_secrets.insert("github_token".into(), "OS keyring".into());
        let (plan, _) = run(&d, &["a 7", "", ""]);
        assert!(plan.config.contains("[comm.slack]"), "{}", plan.config);
    }

    #[test]
    fn a_local_ollama_needs_no_key() {
        let mut d = detected(None, &[]);
        d.ollama = vec!["qwen2.5:7b".into()];
        let (plan, p) = run(&d, &[""]);
        assert!(
            p.said.contains("Ollama on this computer, qwen2.5:7b (free, no key)"),
            "{}",
            p.said
        );
        let config = parse(&plan.config).unwrap_or_else(|e| panic!("{e}\n{}", plan.config));
        let openai = config.llm.openai.as_ref().unwrap();
        assert_eq!(
            (openai.base_url.as_str(), openai.model.as_str()),
            (OLLAMA_URL, "qwen2.5:7b")
        );
        assert!(
            openai.allow_unpriced,
            "a local model has no price; without this Ronin refuses it"
        );
        assert!(plan.secrets.is_empty() && plan.missing.is_empty());
    }

    /// An Azure Repos checkout with `az login` done: Azure DevOps with the CLI's sign-in, no PAT.
    #[test]
    fn azure_repos_with_the_azure_cli_needs_no_token() {
        let root = std::env::temp_dir().join("ronin-setup-azure");
        let mut d = detected(Some(RepoGuess::Local(root.clone())), &[]);
        d.git_root = Some(root);
        d.azure_remote = Some(AzureRemote {
            org: "acme".into(),
            project: "Platform".into(),
        });
        d.az = CliState {
            installed: true,
            signed_in: true,
        };
        d.set_secrets.insert("openai_api_key".into(), "OS keyring".into());
        let (plan, p) = run(&d, &[""]);
        assert!(
            p.said.contains("Azure DevOps: your Azure CLI sign-in (SSO)"),
            "{}",
            p.said
        );
        let config = parse(&plan.config).unwrap_or_else(|e| panic!("{e}\n{}", plan.config));
        let ado = config.trackers.azure_devops.as_ref().unwrap();
        assert_eq!(ado.org_url, "https://dev.azure.com/acme");
        assert_eq!(ado.auth, ronin_trackers::AzureAuth::AzureCli);
        assert!(plan.config.contains("local_git:"), "{}", plan.config);
        assert!(config.scm.github.is_none());
        assert!(plan.secrets.is_empty() && plan.missing.is_empty(), "{:?}", plan.missing);
    }

    /// Changing lines: the tracker to Jira (guessed site, key and email), the model, the engine,
    /// the budget, and ticking Slack.
    #[test]
    fn lines_can_be_changed_by_number() {
        let repo_dir = std::env::temp_dir().join(format!("ronin-setup-repo-{}", std::process::id()));
        std::fs::create_dir_all(repo_dir.join(".git")).unwrap();
        let mut d = detected(Some(RepoGuess::Local(repo_dir.clone())), &["claude_code", "aider"]);
        d.issue_key = Some("PROJ".into());
        d.identity.email = Some("you@acme.test".into());
        d.set_secrets.insert("jira_token".into(), "OS keyring".into());
        let (plan, p) = run(
            &d,
            &[
                "1",
                "2", // config: this folder
                "2",
                "anthropic",
                "claude-sonnet-5-5", // model
                "3",
                "jira",
                "acme.atlassian.net", // invalid: no scheme
                "",                   // the guessed https://acme.atlassian.net
                "",                   // PROJ, from the commits
                "",                   // the git email
                "",                   // the local checkout
                "4",
                "3", // Aider
                "5",
                "12.5", // budget
                "6",    // tick Slack
                "42",   // not a line
                "",     // accept
                "",     // Anthropic key: later
                "xoxb-test-slack",
            ],
        );
        assert!(p.said.contains("Expected a URL starting with https://"));
        assert!(p.said.contains("Type one line number (1 to "));
        assert_eq!(plan.path, d.cwd.join("config.toml"));
        let config = parse(&plan.config).unwrap_or_else(|e| panic!("{e}\n{}", plan.config));
        let jira = config.trackers.jira.as_ref().unwrap();
        assert_eq!(jira.base_url, "https://acme.atlassian.net");
        assert_eq!(jira.default_project.as_deref(), Some("PROJ"));
        assert!(plan.config.contains("email = \"you@acme.test\""));
        assert!(config.scm.github.is_none(), "no GitHub needed for a local checkout");
        assert_eq!(config.llm.anthropic.as_ref().unwrap().model, "claude-sonnet-5-5");
        assert_eq!(config.modes.development.engine.as_deref(), Some("aider"));
        assert_eq!(
            config.agents.aider.unwrap().keys,
            vec![ronin_agents::AiderKey::Anthropic]
        );
        assert_eq!(
            config.budget.max_cost,
            Some(ronin_core::budget::Usd::from_dollars(12.5))
        );
        assert!(config.comm.slack.is_some());
        assert_eq!(names(&plan), vec!["slack_bot_token"]);
        assert_eq!(plan.missing, vec!["anthropic_api_key"], "the stored Jira token is kept");
        let _ = std::fs::remove_dir_all(&repo_dir);
    }

    /// At a terminal, a GitHub CLI that is installed but signed out gets a ticked browser sign-in;
    /// a missing one gets an unticked install. Sign-ins that work replace the token question.
    #[test]
    fn browser_sign_in_and_install_are_offered_at_a_terminal() {
        let mut d = detected(github(), &[]);
        d.interactive = true;
        d.gh.installed = true;
        d.set_secrets.insert("openai_api_key".into(), "OS keyring".into());
        let mut m = Fake {
            works: true,
            ..Fake::default()
        };
        let mut p = Script::new(&[""]);
        let plan = interview(&mut p, &mut m, &d, None, false).unwrap();
        assert!(p.said.contains("[x] Sign in to GitHub in your browser"), "{}", p.said);
        assert_eq!(m.sign_ins, vec![Cli::GitHub]);
        assert!(plan.config.contains("github_cli_login = true"));
        assert!(plan.secrets.is_empty() && plan.missing.is_empty());

        // Not installed: the install is offered unticked; ticking it installs, then signs in. A
        // sign-in that fails falls back to asking for a token.
        d.gh.installed = false;
        d.package_manager = Some(PackageManager::Winget);
        let mut m = Fake::default();
        let mut p = Script::new(&["8", "", ""]);
        let plan = interview(&mut p, &mut m, &d, None, false).unwrap();
        assert!(
            p.said
                .contains("[ ] Install the GitHub CLI and sign in with your browser: no token to paste (winget install --id GitHub.cli --exact)"),
            "{}",
            p.said
        );
        assert!(
            p.said
                .contains("GitHub token: asked next, or tick 8 to sign in with your browser instead"),
            "{}",
            p.said
        );
        assert_eq!(m.installs, vec![Cli::GitHub]);
        assert!(m.sign_ins.is_empty(), "the install failed, so no sign-in");
        assert_eq!(plan.missing, vec!["github_token"]);
        assert!(!plan.config.contains("github_cli_login"));

        // Piped input (no terminal): nothing is offered or run.
        d.interactive = false;
        let mut m = Fake::default();
        let mut p = Script::new(&["", ""]);
        interview(&mut p, &mut m, &d, None, false).unwrap();
        assert!(!p.said.contains("Install the GitHub CLI") && m.installs.is_empty());
    }

    #[test]
    fn yes_takes_the_proposal_without_a_question() {
        let d = detected(github(), &["claude_code"]);
        let mut p = Script::new(&[]);
        let mut m = Fake::default();
        let plan = interview(&mut p, &mut m, &d, None, true).unwrap();
        assert_eq!(plan.missing, vec!["openai_api_key", "github_token"]);
        assert!(plan.mcp.is_some());
        assert!(parse(&plan.config).is_ok());

        let dir = std::env::temp_dir().join(format!("ronin-setup-yes-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let existing = dir.join("config.toml");
        std::fs::write(&existing, "[ronin]\n").unwrap();
        let err = interview(&mut Script::new(&[]), &mut m, &d, Some(&existing), true)
            .unwrap_err()
            .to_string();
        assert!(err.contains("without --yes"), "{err}");
        assert_eq!(std::fs::read_to_string(&existing).unwrap(), "[ronin]\n");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn quitting_cancelling_and_an_existing_config() {
        let d = detected(github(), &[]);
        let mut m = Fake::default();
        let err = interview(&mut Script::new(&["q"]), &mut m, &d, None, false).unwrap_err();
        assert!(is_quit(&err), "{err}");
        let err = interview(&mut Script::new(&[]), &mut m, &d, None, false).unwrap_err();
        assert!(!is_quit(&err) && err.to_string().contains("setup cancelled"), "{err}");
        let err = interview(&mut Script::new(&["9", "x", "0", "99", "?"]), &mut m, &d, None, false)
            .unwrap_err()
            .to_string();
        assert!(err.contains("no valid answer"), "{err}");

        let dir = std::env::temp_dir().join(format!("ronin-setup-existing-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let existing = dir.join("config.toml");
        std::fs::write(&existing, "[ronin]\n").unwrap();
        let err = interview(&mut Script::new(&["", ""]), &mut m, &d, Some(&existing), false)
            .unwrap_err()
            .to_string();
        assert!(err.contains("kept"), "{err}");
        assert_eq!(std::fs::read_to_string(&existing).unwrap(), "[ronin]\n");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn apply_writes_the_config_data_dir_gitignore_and_registers_with_claude_code() {
        let dir = std::env::temp_dir().join(format!("ronin-setup-apply-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join(".gitignore"), "target").unwrap();
        let mut d = detected(github(), &["claude_code"]);
        d.cwd = dir.clone();
        d.git_root = Some(dir.clone());
        d.user_config = None;
        let (plan, p) = run(&d, &["", "", ""]);
        assert!(p.said.contains("Keep .ronin/ and .env out of git"), "{}", p.said);
        assert_eq!(plan.gitignore, Some(dir.join(".gitignore")));
        let args = plan.mcp.clone().unwrap();
        assert_eq!(
            args[args.len() - 3],
            "--config",
            "a config outside the user folder is named"
        );
        // No keyring and no secrets to store: nothing touches the OS keyring here.
        let secrets = Secrets::new(None, false).unwrap();
        let mut m = Fake::default();
        let applied = apply(plan, &secrets, &mut m).await.unwrap();
        assert!(applied.stored.is_empty());
        assert_eq!(applied.mcp, Some(Ok(())));
        assert_eq!(m.mcp.len(), 1);
        assert!(parse(&std::fs::read_to_string(dir.join("config.toml")).unwrap()).is_ok());
        assert!(dir.join(".ronin").is_dir());
        assert_eq!(
            std::fs::read_to_string(dir.join(".gitignore")).unwrap(),
            "target\n.ronin/\n.env\n"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}
