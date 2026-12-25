//! Running elevated, and starting with Windows.
//!
//! Without administrator rights the app cannot read the write counters of
//! services and other users' processes, so the tray app always runs elevated.
//! Windows skips elevated programs in the Run key, so "Start with Windows" is
//! a Task Scheduler task that starts the app at logon "with highest
//! privileges", without a UAC prompt. A normal launch (Start menu,
//! double-click) hands over to that task if it exists, or asks via UAC.

use anyhow::{bail, Context, Result};
use std::os::windows::process::CommandExt;
use std::path::Path;
use std::process::{Command, Output};
use windows::core::{HSTRING, PCWSTR};
use windows::Win32::Foundation::{CloseHandle, HANDLE};
use windows::Win32::Security::{GetTokenInformation, TokenElevation, TOKEN_ELEVATION, TOKEN_QUERY};
use windows::Win32::System::Threading::{
    GetCurrentProcess, GetExitCodeProcess, OpenProcessToken, WaitForSingleObject, INFINITE,
};
use windows::Win32::UI::Shell::{ShellExecuteExW, SEE_MASK_NOASYNC, SEE_MASK_NOCLOSEPROCESS, SHELLEXECUTEINFOW};
use windows::Win32::UI::WindowsAndMessaging::{SW_HIDE, SW_SHOWNORMAL};

/// Flag the logon task passes to the instance it starts.
pub const FROM_TASK: &str = "--from-task";
/// Flag for the instance started through the UAC prompt.
pub const ELEVATED: &str = "--elevated";
/// Hidden helper flag: delete the task from an elevated child (--uninstall).
pub const DELETE_TASK: &str = "--delete-task";
/// Hidden flag the MSI runs on uninstall (as SYSTEM): delete every user's
/// logon task, so none is left pointing at the removed executable.
pub const REMOVE_ALL_TASKS: &str = "--remove-all-tasks";
/// Hidden flag the MSI runs (as SYSTEM) before replacing or removing the
/// exe: make running copies quit.
pub const CLOSE_RUNNING: &str = "--close-running";
/// Hidden flag the MSI runs (as SYSTEM) on a fresh install when "Start with
/// Windows" is ticked: `--create-task-for <user SID> <user name>`.
pub const CREATE_TASK_FOR: &str = "--create-task-for";
/// Prefix of the per-user task names.
const TASK_PREFIX: &str = "SsdWriteMon (";

const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// True when this process runs with administrator rights.
pub fn is_elevated() -> bool {
    // SAFETY: query of our own process token; the handle is closed below.
    unsafe {
        let mut token = HANDLE::default();
        if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token).is_err() {
            return false;
        }
        let mut elevation = TOKEN_ELEVATION::default();
        let mut len = 0u32;
        let ok = GetTokenInformation(
            token,
            TokenElevation,
            Some(&mut elevation as *mut _ as *mut _),
            std::mem::size_of::<TOKEN_ELEVATION>() as u32,
            &mut len,
        )
        .is_ok();
        let _ = CloseHandle(token);
        ok && elevation.TokenIsElevated != 0
    }
}

fn user_id() -> String {
    let user = std::env::var("USERNAME").unwrap_or_default();
    match std::env::var("USERDOMAIN") {
        Ok(domain) if !domain.is_empty() => format!("{domain}\\{user}"),
        _ => user,
    }
}

/// Per-user task name, e.g. "SsdWriteMon (pavel)".
pub fn task_name() -> String {
    format!("{TASK_PREFIX}{})", std::env::var("USERNAME").unwrap_or_default())
}

fn schtasks(args: &[&str]) -> Result<Output> {
    Command::new("schtasks.exe")
        .args(args)
        .creation_flags(CREATE_NO_WINDOW)
        .output()
        .context("running schtasks.exe")
}

fn check(out: Output, what: &str) -> Result<()> {
    if out.status.success() {
        return Ok(());
    }
    let msg = String::from_utf8_lossy(&out.stderr);
    let msg = if msg.trim().is_empty() { String::from_utf8_lossy(&out.stdout) } else { msg };
    bail!("{what} failed: {}", msg.trim())
}

/// Whether the logon task exists (readable without elevation).
pub fn task_exists() -> bool {
    schtasks(&["/Query", "/TN", &task_name()]).is_ok_and(|o| o.status.success())
}

/// The program the user's logon task starts, if the task exists.
fn task_command() -> Option<String> {
    let out = schtasks(&["/Query", "/TN", &task_name(), "/XML"]).ok()?;
    if !out.status.success() {
        return None;
    }
    let xml = String::from_utf8_lossy(&out.stdout);
    let start = xml.find("<Command>")? + "<Command>".len();
    let end = start + xml[start..].find("</Command>")?;
    Some(xml_unescape(xml[start..end].trim().trim_matches('"')))
}

/// Whether the logon task starts this executable, and not another copy
/// (e.g. one installed elsewhere, or a removed one).
pub fn task_runs_this_exe() -> bool {
    match (task_command(), std::env::current_exe()) {
        (Some(cmd), Ok(exe)) => cmd.eq_ignore_ascii_case(&exe.to_string_lossy()),
        _ => false,
    }
}

/// Delete the logon tasks of all users. Needs administrator rights.
pub fn delete_all_tasks() -> Result<()> {
    let out = schtasks(&["/Query", "/FO", "CSV", "/NH"])?;
    let list = String::from_utf8_lossy(&out.stdout);
    let mut failed = Vec::new();
    // Lines look like: "\SsdWriteMon (pavel)","N/A","Running"
    for line in list.lines() {
        let Some(name) = line.strip_prefix("\"\\").and_then(|l| l.split('"').next()) else {
            continue;
        };
        if name.starts_with(TASK_PREFIX) {
            if let Err(e) = schtasks(&["/Delete", "/TN", name, "/F"]).and_then(|o| check(o, name)) {
                failed.push(format!("{e:#}"));
            }
        }
    }
    if failed.is_empty() {
        Ok(())
    } else {
        bail!("{}", failed.join("; "))
    }
}

/// Register the logon task for the running executable. Needs elevation.
pub fn create_task() -> Result<()> {
    register_task(&task_name(), &user_id(), None)
}

/// Register the logon task for another user, given by SID and account name
/// (the MSI, running as SYSTEM, for the user installing). The task grants
/// that user the same full access it has to a task it created itself, so
/// the app can find and start it without administrator rights.
pub fn create_task_for(sid: &str, name: &str) -> Result<()> {
    let valid_sid = sid.starts_with("S-1-") && sid[4..].chars().all(|c| c.is_ascii_digit() || c == '-');
    if !valid_sid || name.trim().is_empty() {
        bail!("invalid user {name:?} ({sid})");
    }
    if sid == "S-1-5-18" {
        bail!("not creating a logon task for the SYSTEM account");
    }
    let sddl = format!("D:(A;;FA;;;BA)(A;;FA;;;SY)(A;;FA;;;{sid})");
    register_task(&format!("{TASK_PREFIX}{name})"), sid, Some(&sddl))
}

fn register_task(name: &str, user: &str, sddl: Option<&str>) -> Result<()> {
    let exe = std::env::current_exe().context("locating own executable")?;
    let xml = task_xml(&exe, user, sddl);
    let file = std::env::temp_dir().join(format!("SsdWriteMon-task-{}.xml", std::process::id()));
    // Task Scheduler expects UTF-16 with a byte-order mark.
    let bytes: Vec<u8> = std::iter::once(0xFEFFu16)
        .chain(xml.encode_utf16())
        .flat_map(u16::to_le_bytes)
        .collect();
    std::fs::write(&file, bytes).with_context(|| format!("writing {}", file.display()))?;
    let out = schtasks(&["/Create", "/TN", name, "/XML", &file.to_string_lossy(), "/F"]);
    let _ = std::fs::remove_file(&file);
    check(out?, "creating the logon task")
}

/// Remove the logon task. Needs elevation.
pub fn delete_task() -> Result<()> {
    check(schtasks(&["/Delete", "/TN", &task_name(), "/F"])?, "deleting the logon task")
}

/// Start the app through the task (elevated, without a UAC prompt).
pub fn run_task() -> Result<()> {
    check(schtasks(&["/Run", "/TN", &task_name()])?, "starting the logon task")
}

/// Start this executable elevated with `args` (shows the UAC prompt) without
/// waiting. Errors if the user declines the prompt.
pub fn relaunch_elevated(args: &str) -> Result<()> {
    shell_runas(args, false)
}

/// Run this executable elevated with `args` (shows the UAC prompt) and wait
/// for it. Errors if the user declines the prompt or the child fails.
pub fn run_elevated_and_wait(args: &str) -> Result<()> {
    shell_runas(args, true)
}

/// Quote a path for a command line. Paths can't contain quotes, but a
/// trailing backslash would escape the closing one.
pub fn quote_path(path: &Path) -> String {
    let p = path.to_string_lossy();
    let slashes = p.len() - p.trim_end_matches('\\').len();
    format!("\"{p}{}\"", "\\".repeat(slashes))
}

fn shell_runas(args: &str, wait: bool) -> Result<()> {
    let exe = std::env::current_exe().context("locating own executable")?;
    let exe = HSTRING::from(exe.as_os_str());
    let verb = HSTRING::from("runas");
    let params = HSTRING::from(args);
    let mut info = SHELLEXECUTEINFOW {
        cbSize: std::mem::size_of::<SHELLEXECUTEINFOW>() as u32,
        fMask: SEE_MASK_NOASYNC | if wait { SEE_MASK_NOCLOSEPROCESS } else { 0 },
        lpVerb: PCWSTR(verb.as_ptr()),
        lpFile: PCWSTR(exe.as_ptr()),
        lpParameters: PCWSTR(params.as_ptr()),
        // The relaunched tray app shows its window; Windows would apply a
        // hidden show state to that window. The waited-for helpers have no UI.
        nShow: if wait { SW_HIDE.0 } else { SW_SHOWNORMAL.0 },
        ..Default::default()
    };
    // SAFETY: `info` and the strings it points to outlive the call; the
    // returned process handle is waited on and closed.
    unsafe {
        ShellExecuteExW(&mut info).context("administrator permission was not granted")?;
        if !wait {
            return Ok(());
        }
        if info.hProcess.is_invalid() {
            bail!("could not start the elevated helper");
        }
        WaitForSingleObject(info.hProcess, INFINITE);
        let mut code = 1u32;
        let _ = GetExitCodeProcess(info.hProcess, &mut code);
        let _ = CloseHandle(info.hProcess);
        if code != 0 {
            bail!("the elevated helper failed (exit code {code})");
        }
    }
    Ok(())
}

fn xml_unescape(s: &str) -> String {
    s.replace("&quot;", "\"").replace("&lt;", "<").replace("&gt;", ">").replace("&apos;", "'").replace("&amp;", "&")
}

fn xml_escape(s: &str) -> String {
    s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;").replace('"', "&quot;")
}

/// Task definition. Unlike `schtasks /SC ONLOGON` defaults, it also runs on
/// battery and has no 72-hour execution limit, so the monitor keeps running.
fn task_xml(exe: &Path, user: &str, sddl: Option<&str>) -> String {
    let exe = xml_escape(&exe.to_string_lossy());
    let user = xml_escape(user);
    let sd = sddl
        .map(|s| format!("\n    <SecurityDescriptor>{}</SecurityDescriptor>", xml_escape(s)))
        .unwrap_or_default();
    format!(
        r#"<?xml version="1.0" encoding="UTF-16"?>
<Task version="1.2" xmlns="http://schemas.microsoft.com/windows/2004/02/mit/task">
  <RegistrationInfo>
    <Description>SSD Write Monitor: warns about excessive disk writes by any process.</Description>{sd}
  </RegistrationInfo>
  <Triggers>
    <LogonTrigger>
      <Enabled>true</Enabled>
      <UserId>{user}</UserId>
    </LogonTrigger>
  </Triggers>
  <Principals>
    <Principal id="Author">
      <UserId>{user}</UserId>
      <LogonType>InteractiveToken</LogonType>
      <RunLevel>HighestAvailable</RunLevel>
    </Principal>
  </Principals>
  <Settings>
    <MultipleInstancesPolicy>IgnoreNew</MultipleInstancesPolicy>
    <DisallowStartIfOnBatteries>false</DisallowStartIfOnBatteries>
    <StopIfGoingOnBatteries>false</StopIfGoingOnBatteries>
    <AllowHardTerminate>true</AllowHardTerminate>
    <StartWhenAvailable>false</StartWhenAvailable>
    <RunOnlyIfNetworkAvailable>false</RunOnlyIfNetworkAvailable>
    <IdleSettings>
      <StopOnIdleEnd>false</StopOnIdleEnd>
      <RestartOnIdle>false</RestartOnIdle>
    </IdleSettings>
    <AllowStartOnDemand>true</AllowStartOnDemand>
    <Enabled>true</Enabled>
    <Hidden>false</Hidden>
    <RunOnlyIfIdle>false</RunOnlyIfIdle>
    <WakeToRun>false</WakeToRun>
    <ExecutionTimeLimit>PT0S</ExecutionTimeLimit>
    <Priority>7</Priority>
  </Settings>
  <Actions Context="Author">
    <Exec>
      <Command>{exe}</Command>
      <Arguments>{FROM_TASK}</Arguments>
    </Exec>
  </Actions>
</Task>
"#
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quotes_paths() {
        assert_eq!(quote_path(Path::new(r"C:\My Files\a.toml")), r#""C:\My Files\a.toml""#);
        assert_eq!(quote_path(Path::new(r"C:\x\")), r#""C:\x\\""#);
    }
}
