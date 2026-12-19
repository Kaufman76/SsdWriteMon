//! Per-process I/O sampling via Win32.
//!
//! Uses `CreateToolhelp32Snapshot` + `Process32First/Next` to enumerate
//! processes and `GetProcessIoCounters` to read each process's cumulative
//! `WriteTransferCount`. No PDH, no localized category names.

use anyhow::{Context, Result};
use windows::Win32::Foundation::{CloseHandle, HANDLE};
use windows::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, PROCESSENTRY32W, TH32CS_SNAPPROCESS,
};
use windows::Win32::System::Threading::{
    GetProcessIoCounters, IO_COUNTERS, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION,
};

/// One snapshot of a single process's cumulative write volume.
#[derive(Debug, Clone)]
pub struct ProcSample {
    pub pid: u32,
    /// Base executable name as reported by the OS (e.g. "chrome.exe").
    pub name: String,
    /// Cumulative bytes written by the process since it started, or `None`
    /// when the process cannot be opened (protected / access denied).
    pub write_bytes: Option<u64>,
}

/// Enumerate all processes and read their cumulative write-byte counters.
pub fn sample_processes() -> Result<Vec<ProcSample>> {
    Ok(list_processes()?
        .into_iter()
        .map(|(pid, name)| ProcSample { pid, write_bytes: read_write_bytes(pid), name })
        .collect())
}

/// PID and executable name of every process (cheap: no process is opened).
pub fn list_processes() -> Result<Vec<(u32, String)>> {
    let mut out = Vec::new();
    // SAFETY: all calls are plain Win32 reads with valid arguments.
    unsafe {
        let snapshot: HANDLE = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0)
            .context("CreateToolhelp32Snapshot failed")?;

        let mut entry: PROCESSENTRY32W = std::mem::zeroed();
        entry.dwSize = std::mem::size_of::<PROCESSENTRY32W>() as u32;

        let mut ok = Process32FirstW(snapshot, &mut entry);
        while ok.is_ok() {
            if entry.th32ProcessID != 0 {
                out.push((entry.th32ProcessID, wide_to_string(&entry.szExeFile)));
            }
            ok = Process32NextW(snapshot, &mut entry);
        }
        let _ = CloseHandle(snapshot);
    }
    Ok(out)
}

/// Full Win32 path of a process's executable, or None (no access, or no
/// file behind it, as for System).
pub fn process_path(pid: u32) -> Option<String> {
    use windows::Win32::System::Threading::{QueryFullProcessImageNameW, PROCESS_NAME_WIN32};
    // SAFETY: OpenProcess/QueryFullProcessImageNameW/CloseHandle on a pid,
    // writing into a buffer whose length is passed along.
    unsafe {
        let handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid).ok()?;
        let mut buf = vec![0u16; 32768];
        let mut len = buf.len() as u32;
        let ok = QueryFullProcessImageNameW(handle, PROCESS_NAME_WIN32, windows::core::PWSTR(buf.as_mut_ptr()), &mut len);
        let _ = CloseHandle(handle);
        ok.ok()?;
        let path = String::from_utf16_lossy(&buf[..len as usize]);
        // Only real files (System and the like report no usable path).
        std::path::Path::new(&path).is_file().then_some(path)
    }
}

/// Read a process's cumulative WriteTransferCount. Returns None if we cannot
/// open the process (protected / other-user / access denied).
fn read_write_bytes(pid: u32) -> Option<u64> {
    // SAFETY: OpenProcess/GetProcessIoCounters/CloseHandle on a valid pid.
    unsafe {
        let handle: HANDLE = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid)
            .ok()?;
        let mut counters: IO_COUNTERS = std::mem::zeroed();
        let res = GetProcessIoCounters(handle, &mut counters);
        let _ = CloseHandle(handle);
        res.ok()?;
        Some(counters.WriteTransferCount)
    }
}

fn wide_to_string(buf: &[u16]) -> String {
    let end = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
    String::from_utf16_lossy(&buf[..end])
}