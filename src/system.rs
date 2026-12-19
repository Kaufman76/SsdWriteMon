//! OS integration: single instance, console attach, legacy autostart
//! cleanup, and the installer's request to quit.

use crate::registry;
use anyhow::{Context, Result};
use windows::core::HSTRING;
use windows::Win32::Foundation::{CloseHandle, GetLastError, ERROR_ALREADY_EXISTS, HANDLE};
use windows::Win32::System::Console::{AttachConsole, ATTACH_PARENT_PROCESS};
use windows::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, PROCESSENTRY32W, TH32CS_SNAPPROCESS,
};
use windows::Win32::System::Threading::{
    CreateEventW, CreateMutexW, OpenProcess, ResetEvent, SetEvent, TerminateProcess, PROCESS_TERMINATE,
};

const RUN_KEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";
const RUN_VALUE: &str = "SsdWriteMon";

/// Remove the Run-key autostart entry earlier versions used; starting with
/// Windows is now the elevated logon task (see elevation.rs).
pub fn remove_legacy_autostart() -> Result<()> {
    registry::delete_value(RUN_KEY, RUN_VALUE)
}

/// Holds the named mutex for the lifetime of the tray instance.
pub struct InstanceGuard(HANDLE);

impl Drop for InstanceGuard {
    fn drop(&mut self) {
        // SAFETY: we own the handle.
        unsafe {
            let _ = CloseHandle(self.0);
        }
    }
}

/// Returns `None` if another tray instance is already running.
pub fn single_instance() -> Option<InstanceGuard> {
    // SAFETY: plain Win32 calls. If the mutex already exists our handle is
    // closed again, so waiting callers do not keep the object alive. An
    // elevated instance's mutex cannot be opened from a non-elevated process
    // at all (access denied), which also means "already running".
    unsafe {
        let handle =
            CreateMutexW(None, false, &HSTRING::from("Local\\SsdWriteMon.SingleInstance")).ok()?;
        if GetLastError() == ERROR_ALREADY_EXISTS {
            let _ = CloseHandle(handle);
            return None;
        }
        Some(InstanceGuard(handle))
    }
}

/// Like `single_instance`, but waits up to `timeout` for a previous
/// instance to exit (used when one instance hands over to another).
pub fn single_instance_wait(timeout: std::time::Duration) -> Option<InstanceGuard> {
    let deadline = std::time::Instant::now() + timeout;
    loop {
        if let Some(guard) = single_instance() {
            return Some(guard);
        }
        if std::time::Instant::now() >= deadline {
            return None;
        }
        std::thread::sleep(std::time::Duration::from_millis(200));
    }
}

/// The release build is a GUI-subsystem app with no console. For the CLI
/// modes, attach to the console of the shell that started us so that
/// `println!` output is visible there.
pub fn attach_parent_console() {
    // SAFETY: no preconditions; fails harmlessly if there is no parent console.
    unsafe {
        let _ = AttachConsole(ATTACH_PARENT_PROCESS);
    }
}

// ------------------------------------------------------- installer exit ---

/// System-wide event the installer sets (as SYSTEM, from session 0) to ask
/// every running copy, in any user session, to quit before it replaces or
/// removes the exe. Restart Manager would normally do this, but policy can
/// turn it off (DisableAutomaticApplicationShutdown). Created by the
/// elevated tray app, so only administrators and SYSTEM can open it.
const EXIT_EVENT: &str = "Global\\SsdWriteMon.Exit";
/// Process name of every copy, wherever it runs from.
const EXE_NAME: &str = "ssd-writemon.exe";

/// Handle of the exit event, kept open for the tray app's lifetime.
pub struct ExitSignal(HANDLE);

impl ExitSignal {
    /// Open or create the event. `None` without the rights to do so (a
    /// non-elevated debug run), in which case the app just can't be asked.
    pub fn open() -> Option<Self> {
        // SAFETY: plain Win32 call; the handle is owned by the result.
        let h = unsafe { CreateEventW(None, true, false, &HSTRING::from(EXIT_EVENT)) }.ok()?;
        Some(Self(h))
    }

    pub fn handle(&self) -> HANDLE {
        self.0
    }
}

impl Drop for ExitSignal {
    fn drop(&mut self) {
        // SAFETY: we own the handle.
        unsafe {
            let _ = CloseHandle(self.0);
        }
    }
}

/// Process ids of running copies other than this process.
fn running_copies() -> Vec<u32> {
    let me = std::process::id();
    let mut pids = Vec::new();
    // SAFETY: snapshot handle closed below; the entry is sized as required.
    unsafe {
        let Ok(snap) = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) else {
            return pids;
        };
        let mut entry = PROCESSENTRY32W { dwSize: std::mem::size_of::<PROCESSENTRY32W>() as u32, ..Default::default() };
        let mut ok = Process32FirstW(snap, &mut entry).is_ok();
        while ok {
            let len = entry.szExeFile.iter().position(|&c| c == 0).unwrap_or(entry.szExeFile.len());
            let name = String::from_utf16_lossy(&entry.szExeFile[..len]);
            if entry.th32ProcessID != me && name.eq_ignore_ascii_case(EXE_NAME) {
                pids.push(entry.th32ProcessID);
            }
            ok = Process32NextW(snap, &mut entry).is_ok();
        }
        let _ = CloseHandle(snap);
    }
    pids
}

/// Run by the installer before it replaces or removes the exe: ask every
/// running copy to quit, wait for them, and end any that don't respond
/// (e.g. versions from before this signal existed).
pub fn close_running_copies(timeout: std::time::Duration) -> Result<()> {
    let signal = ExitSignal::open().context("opening the exit event")?;
    // SAFETY: plain calls on our own event / processes we open here.
    unsafe {
        SetEvent(signal.handle()).context("signalling running copies")?;
        let deadline = std::time::Instant::now() + timeout;
        while !running_copies().is_empty() && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(200));
        }
        for pid in running_copies() {
            if let Ok(p) = OpenProcess(PROCESS_TERMINATE, false, pid) {
                let _ = TerminateProcess(p, 1);
                let _ = CloseHandle(p);
            }
        }
        // Copies started after the installer finishes must not see it set.
        let _ = ResetEvent(signal.handle());
    }
    Ok(())
}
