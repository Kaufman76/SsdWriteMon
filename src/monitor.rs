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

/// One entry of the process list.
#[derive(Debug, Clone)]
pub struct ProcEntry {
    pub pid: u32,
    /// ID of the process that started it, which may have exited since (and
    /// its ID may belong to another process by now).
    pub parent_pid: u32,
    /// Base executable name.
    pub name: String,
}

/// Read the cumulative write-byte counters of all listed processes.
pub fn sample_processes(list: &[ProcEntry]) -> Vec<ProcSample> {
    list.iter()
        .map(|e| ProcSample { pid: e.pid, write_bytes: read_write_bytes(e.pid), name: e.name.clone() })
        .collect()
}

/// All processes (cheap: none is opened).
pub fn list_processes() -> Result<Vec<ProcEntry>> {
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
                out.push(ProcEntry {
                    pid: entry.th32ProcessID,
                    parent_pid: entry.th32ParentProcessID,
                    name: wide_to_string(&entry.szExeFile),
                });
            }
            ok = Process32NextW(snapshot, &mut entry);
        }
        let _ = CloseHandle(snapshot);
    }
    Ok(out)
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