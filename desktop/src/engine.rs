//! Finding and starting Ronin's engine: `ronin serve --api`, owned by this app.
//!
//! The engine gets a fresh random token for its API on every start, listens on a free port on
//! 127.0.0.1 only, runs with no console window, and is stopped when the app quits. It reads the
//! user's own `config.toml`, exactly like the CLI.
//!
//! Built to run all day without getting in the way: Ronin and everything it starts (the coding
//! agent, builds, tests) run at below-normal priority, so the computer stays responsive while it
//! works; and the engine holds a pipe from this app, so if the app ever crashes the pipe closes
//! and the engine stops cleanly instead of running on unseen.

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use tokio::process::{Child, Command};

use crate::api::Api;

/// Ronin's per-user config folder: where `config.toml` and `desktop.json` live.
pub fn config_dir() -> Option<PathBuf> {
    let env = |k: &str| std::env::var_os(k).filter(|v| !v.is_empty()).map(PathBuf::from);
    if cfg!(windows) {
        env("APPDATA").map(|d| d.join("ronin"))
    } else if cfg!(target_os = "macos") {
        env("HOME").map(|d| d.join("Library/Application Support/ronin"))
    } else {
        env("XDG_CONFIG_HOME")
            .or_else(|| env("HOME").map(|h| h.join(".config")))
            .map(|d| d.join("ronin"))
    }
}

fn exe_name() -> &'static str {
    if cfg!(windows) { "ronin.exe" } else { "ronin" }
}

/// `RONIN_BIN`, then next to this app, then where the installer puts it, then `PATH`.
pub fn find_ronin() -> Option<PathBuf> {
    let mut candidates = Vec::new();
    if let Some(p) = std::env::var_os("RONIN_BIN") {
        candidates.push(PathBuf::from(p));
    }
    if let Some(dir) = std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(Path::to_path_buf))
    {
        candidates.push(dir.join(exe_name()));
    }
    if cfg!(windows) {
        if let Some(local) = std::env::var_os("LOCALAPPDATA") {
            candidates.push(PathBuf::from(local).join("Programs").join("ronin").join(exe_name()));
        }
    } else if let Some(home) = std::env::var_os("HOME") {
        candidates.push(PathBuf::from(home).join(".local/bin").join(exe_name()));
    }
    if let Some(path) = std::env::var_os("PATH") {
        candidates.extend(std::env::split_paths(&path).map(|d| d.join(exe_name())));
    }
    candidates.into_iter().find(|p| p.is_file())
}

/// Where the engine runs: Ronin's config folder, so it reads the user's `config.toml` (a
/// `config.toml` in the working folder would win over it).
pub fn work_dir() -> PathBuf {
    config_dir().filter(|d| d.is_dir()).unwrap_or_else(std::env::temp_dir)
}

pub fn log_path() -> PathBuf {
    work_dir().join("desktop-engine.log")
}

/// The log of the engine before this one: kept across a restart, so a crash can be looked into.
pub fn previous_log_path() -> PathBuf {
    work_dir().join("desktop-engine.previous.log")
}

pub fn command(exe: &Path) -> Command {
    let mut cmd = Command::new(exe);
    cmd.current_dir(work_dir()).stdin(Stdio::null());
    #[cfg(windows)]
    {
        // Children inherit the priority class: the coding agent and builds Ronin runs stay below
        // what the person at the computer is doing.
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        const BELOW_NORMAL_PRIORITY_CLASS: u32 = 0x0000_4000;
        cmd.creation_flags(CREATE_NO_WINDOW | BELOW_NORMAL_PRIORITY_CLASS);
    }
    cmd
}

fn free_port() -> Result<u16, String> {
    std::net::TcpListener::bind("127.0.0.1:0")
        .and_then(|l| l.local_addr())
        .map(|a| a.port())
        .map_err(|e| format!("no free port on this computer ({e})"))
}

/// The last few lines of the engine's log, for a message when it won't start.
fn tail(path: &Path) -> String {
    let text = std::fs::read_to_string(path).unwrap_or_default();
    let lines: Vec<&str> = text.lines().filter(|l| !l.trim().is_empty()).collect();
    lines[lines.len().saturating_sub(3)..].join(" ")
}

pub struct Engine {
    pub exe: PathBuf,
    pub api: Api,
    pub child: Child,
}

/// Starts the engine and waits until its API answers (at most 45 seconds).
pub async fn start(exe: &Path) -> Result<Engine, String> {
    let log = log_path();
    if log.is_file() {
        let _ = std::fs::rename(&log, previous_log_path());
    }
    match start_with(exe, true).await {
        // A Ronin from before `--exit-with-stdin`: start it the old way.
        Err(e) if e.contains("exit-with-stdin") => start_with(exe, false).await,
        other => other,
    }
}

async fn start_with(exe: &Path, tied: bool) -> Result<Engine, String> {
    let port = free_port()?;
    let addr = format!("127.0.0.1:{port}");
    let token = uuid::Uuid::new_v4().simple().to_string();
    let log = log_path();
    let out = std::fs::File::create(&log).map_err(|e| format!("can't write {} ({e})", log.display()))?;
    let err = out.try_clone().map_err(|e| e.to_string())?;
    let mut cmd = command(exe);
    cmd.args(["serve", "--api", "--bind", &addr]);
    if tied {
        // The engine stops when this pipe closes: when this app exits, crash included. The
        // write end lives in `child.stdin` for as long as the app holds the child.
        cmd.arg("--exit-with-stdin").stdin(Stdio::piped());
    }
    let mut child = cmd
        .env("RONIN_API_TOKEN", &token)
        .stdout(out)
        .stderr(err)
        .kill_on_drop(true)
        .spawn()
        .map_err(|e| format!("couldn't start {} ({e})", exe.display()))?;
    let api = Api::new(format!("http://{addr}"), token);
    for _ in 0..90 {
        if let Ok(Some(status)) = child.try_wait() {
            return Err(format!("Ronin stopped while starting ({status}). {}", tail(&log)));
        }
        if api.healthy().await {
            return Ok(Engine {
                exe: exe.to_path_buf(),
                api,
                child,
            });
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
    let _ = child.start_kill();
    Err("Ronin didn't answer within 45 seconds.".into())
}

/// Fetches open tasks from the trackers: `ronin tasks pull`, optionally only `me`'s.
pub async fn pull(exe: &Path, me: Option<&str>) -> Result<(), String> {
    let mut cmd = command(exe);
    cmd.args(["tasks", "pull", "--status", "todo", "--status", "in_progress"]);
    if let Some(me) = me {
        cmd.args(["--assignee", me]);
    }
    let output = tokio::time::timeout(Duration::from_secs(120), cmd.output())
        .await
        .map_err(|_| "Fetching tasks took longer than 2 minutes.".to_string())?
        .map_err(|e| format!("couldn't run Ronin ({e})"))?;
    if output.status.success() {
        Ok(())
    } else {
        let text = String::from_utf8_lossy(&output.stderr);
        let last = text
            .lines()
            .rev()
            .find(|l| !l.trim().is_empty())
            .unwrap_or("no details");
        Err(format!("Ronin couldn't fetch your tasks: {}", last.trim()))
    }
}

/// Runs one `ronin` command and returns what it printed. `input` goes to its stdin (a secret for
/// `ronin secrets set`, never on the command line). The error is Ronin's last line of output.
pub async fn cli(exe: &Path, args: &[&str], input: Option<&str>, timeout: Duration) -> Result<String, String> {
    use tokio::io::AsyncWriteExt;
    let mut cmd = command(exe);
    cmd.args(args)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    if input.is_some() {
        cmd.stdin(Stdio::piped());
    }
    let mut child = cmd.spawn().map_err(|e| format!("couldn't run Ronin ({e})"))?;
    if let (Some(text), Some(mut stdin)) = (input, child.stdin.take()) {
        stdin
            .write_all(text.as_bytes())
            .await
            .map_err(|e| format!("couldn't talk to Ronin ({e})"))?;
        drop(stdin);
    }
    let output = tokio::time::timeout(timeout, child.wait_with_output())
        .await
        .map_err(|_| format!("Ronin took longer than {} seconds.", timeout.as_secs()))?
        .map_err(|e| format!("couldn't run Ronin ({e})"))?;
    if output.status.success() {
        return Ok(String::from_utf8_lossy(&output.stdout).into_owned());
    }
    let text = format!(
        "{}
{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let last = text
        .lines()
        .rev()
        .find(|l| !l.trim().is_empty())
        .unwrap_or("no details");
    Err(last.trim().trim_start_matches("Error: ").to_string())
}
