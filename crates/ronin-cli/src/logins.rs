//! Sign-ins that already exist on this machine, so Ronin can reuse them instead of asking for
//! tokens: the GitHub CLI (`gh`) and the Azure CLI (`az`). These functions only ask
//! (`gh auth token`, `az account show`); signing in is the CLI's own, interactive command.

use std::path::PathBuf;
use std::process::{Output, Stdio};
use std::time::Duration;

use ronin_core::secret::Secret;
use ronin_core::workspace::resolve_program;

const TIMEOUT: Duration = Duration::from_secs(20);

/// Is `program` on `PATH` (with Windows' executable extensions)?
pub fn on_path(program: &str) -> bool {
    let Some(path) = std::env::var_os("PATH") else {
        return false;
    };
    let exts: &[&str] = if cfg!(windows) {
        &[".exe", ".cmd", ".bat", ""]
    } else {
        &[""]
    };
    std::env::split_paths(&path).any(|dir| exts.iter().any(|ext| dir.join(format!("{program}{ext}")).is_file()))
}

/// Where `name` runs from: `PATH` first, then where its installer puts it, since a CLI installed
/// a moment ago is not on this process's `PATH` yet. The bare name when neither has it.
pub fn program(name: &str) -> PathBuf {
    if on_path(name) {
        return resolve_program(name);
    }
    known_locations(name)
        .into_iter()
        .find(|p| p.is_file())
        .unwrap_or_else(|| PathBuf::from(name))
}

/// Is `name` installed, on `PATH` or where its installer puts it?
pub fn installed(name: &str) -> bool {
    on_path(name) || program(name).is_file()
}

fn known_locations(name: &str) -> Vec<PathBuf> {
    let env = |k: &str| std::env::var_os(k).map(PathBuf::from);
    let mut out = Vec::new();
    if cfg!(windows) {
        let program_files = [env("ProgramFiles"), env("ProgramFiles(x86)")];
        match name {
            "gh" => {
                out.extend(
                    program_files
                        .iter()
                        .flatten()
                        .map(|d| d.join("GitHub CLI").join("gh.exe")),
                );
                out.extend(env("LOCALAPPDATA").map(|d| d.join("Programs").join("GitHub CLI").join("gh.exe")));
            }
            "az" => out.extend(program_files.iter().flatten().map(|d| {
                d.join("Microsoft SDKs")
                    .join("Azure")
                    .join("CLI2")
                    .join("wbin")
                    .join("az.cmd")
            })),
            _ => {}
        }
    } else {
        for dir in ["/opt/homebrew/bin", "/usr/local/bin", "/home/linuxbrew/.linuxbrew/bin"] {
            out.push(PathBuf::from(dir).join(name));
        }
    }
    out
}

/// Runs `program args…` quietly with a timeout. `None` when it is missing, fails to start or
/// takes too long.
pub async fn run(program: &str, args: &[&str]) -> Option<Output> {
    let mut cmd = tokio::process::Command::new(self::program(program));
    cmd.args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    tokio::time::timeout(TIMEOUT, cmd.output()).await.ok()?.ok()
}

/// The GitHub CLI's token for github.com (`gh auth token`), when it is installed and signed in.
/// `gh` also hands out `GH_TOKEN` / `GITHUB_TOKEN` when one is set.
pub async fn github_cli_token() -> Option<Secret> {
    let out = run("gh", &["auth", "token"]).await?;
    let token = String::from_utf8_lossy(&out.stdout).trim().to_string();
    (out.status.success() && !token.is_empty() && !token.contains(char::is_whitespace)).then(|| Secret::new(token))
}

/// Is the Azure CLI signed in (`az account show`)?
pub async fn azure_cli_signed_in() -> bool {
    run("az", &["account", "show", "--output", "none"])
        .await
        .is_some_and(|out| out.status.success())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_missing_program_is_none() {
        assert!(!on_path("ronin-test-no-such-cli"));
        assert!(!installed("ronin-test-no-such-cli"));
        assert_eq!(
            program("ronin-test-no-such-cli"),
            PathBuf::from("ronin-test-no-such-cli")
        );
        assert!(run("ronin-test-no-such-cli", &[]).await.is_none());
    }
}
