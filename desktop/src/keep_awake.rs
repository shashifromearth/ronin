//! Keeping the computer awake while Autopilot is on, and starting Ronin when Windows starts.
//!
//! Awake: each call tells Windows the system is in use, which restarts its sleep timer; the app
//! calls it every 30 seconds while Autopilot is on and simply stops when it is off, so nothing is
//! left switched on. A closed laptop lid still sleeps unless Windows' power settings say "Do
//! nothing" for it, which the window explains.
//!
//! Start at sign-in: a per-user entry in Windows' startup list (`HKCU\...\Run`), written and
//! removed with Windows' own `reg` tool. Ronin then starts in the tray, window hidden.

use std::path::Path;

/// Restarts Windows' sleep timer (the system, not the screen).
#[cfg(windows)]
#[allow(unsafe_code)]
pub fn nudge() {
    use windows_sys::Win32::System::Power::{ES_SYSTEM_REQUIRED, SetThreadExecutionState};
    // SAFETY: a plain flag argument; no pointers, nothing to free, callable from any thread.
    unsafe {
        SetThreadExecutionState(ES_SYSTEM_REQUIRED);
    }
}

#[cfg(not(windows))]
pub fn nudge() {}

const RUN_KEY: &str = r"HKCU\Software\Microsoft\Windows\CurrentVersion\Run";
const VALUE: &str = "Ronin Desktop";

/// The command line Windows runs at sign-in.
pub fn startup_command(exe: &Path) -> String {
    format!("\"{}\" --autostart", exe.display())
}

fn reg(args: &[&str]) -> std::io::Result<std::process::Output> {
    let mut cmd = std::process::Command::new("reg");
    cmd.args(args);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    cmd.output()
}

/// Does Windows start Ronin at sign-in?
pub fn starts_at_sign_in() -> bool {
    cfg!(windows) && reg(&["query", RUN_KEY, "/v", VALUE]).is_ok_and(|o| o.status.success())
}

/// Adds or removes the startup entry for this copy of the app.
pub fn set_start_at_sign_in(on: bool) -> Result<(), String> {
    if !cfg!(windows) {
        return Err("Starting at sign-in is only set up on Windows.".into());
    }
    let output = if on {
        let exe = std::env::current_exe().map_err(|e| format!("couldn't find this app ({e})"))?;
        reg(&[
            "add",
            RUN_KEY,
            "/v",
            VALUE,
            "/t",
            "REG_SZ",
            "/d",
            &startup_command(&exe),
            "/f",
        ])
    } else {
        if !starts_at_sign_in() {
            return Ok(());
        }
        reg(&["delete", RUN_KEY, "/v", VALUE, "/f"])
    }
    .map_err(|e| format!("couldn't change the startup list ({e})"))?;
    if output.status.success() {
        Ok(())
    } else {
        Err(format!(
            "Windows didn't change the startup list: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_startup_command_quotes_the_path_and_starts_in_the_tray() {
        let exe = Path::new(r"C:\Users\a b\Programs\ronin\Ronin Desktop.exe");
        assert_eq!(
            startup_command(exe),
            r#""C:\Users\a b\Programs\ronin\Ronin Desktop.exe" --autostart"#
        );
    }
}
