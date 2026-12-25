//! Who the writing processes are: path, starter, start and exit time, and
//! what their file says about itself.
//!
//! Installers often unpack a program into a temporary folder, run it and
//! delete it again, so all of this is recorded while the process runs: path
//! and parent when it starts, the rest (which needs the process or its file)
//! by a helper thread at its first counted write.

use crate::monitor::ProcEntry;
use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, OnceLock};
use windows::core::{HSTRING, PWSTR};
use windows::Wdk::System::Threading::{NtQueryInformationProcess, ProcessCommandLineInformation};
use windows::Win32::Foundation::{CloseHandle, FILETIME, HANDLE, UNICODE_STRING};
use windows::Win32::Storage::FileSystem::{
    GetFileVersionInfoSizeW, GetFileVersionInfoW, GetLogicalDrives, QueryDosDeviceW, VerQueryValueW,
};
use windows::Win32::System::SystemInformation::GetSystemTimeAsFileTime;
use windows::Win32::System::Threading::{
    GetProcessTimes, OpenProcess, QueryFullProcessImageNameW, PROCESS_NAME_WIN32,
    PROCESS_QUERY_LIMITED_INFORMATION,
};

/// Longest chain of starters kept per process.
const MAX_ANCESTORS: usize = 8;
/// Command lines can be up to 32,767 characters; keep the start.
const MAX_COMMAND: usize = 2000;
/// Start times of the same process from different sources agree to within
/// this (100 ns units).
const SAME_START: u64 = 10_000;

/// What stays the same for a process's lifetime.
#[derive(Debug)]
pub struct Id {
    pub pid: u32,
    /// Executable name, e.g. "setup.exe".
    pub name: String,
    /// Full path, if there is a file behind the process and it is known.
    pub path: Option<String>,
    /// Start time (FILETIME), 0 if unknown.
    pub started: u64,
}

/// What a process's file and command line say.
#[derive(Debug, Default, Clone, PartialEq)]
pub struct Details {
    pub command_line: Option<String>,
    pub version: Version,
}

/// Version resource of an executable. Anyone can write anything there: it
/// describes the file, it doesn't prove who made it.
#[derive(Debug, Default, Clone, PartialEq)]
pub struct Version {
    pub description: Option<String>,
    pub product: Option<String>,
    pub company: Option<String>,
    pub version: Option<String>,
}

#[derive(Debug)]
pub struct Proc {
    pub id: Arc<Id>,
    parent_pid: u32,
    /// Starter, its starter and so on; unset while the starter isn't known.
    ancestors: OnceLock<Vec<Arc<Id>>>,
    /// Exit time (FILETIME), 0 while running.
    exited: AtomicU64,
    details: OnceLock<Details>,
    details_asked: AtomicBool,
}

impl Proc {
    fn new(id: Id, parent_pid: u32) -> Self {
        Self {
            id: Arc::new(id),
            parent_pid,
            ancestors: OnceLock::new(),
            exited: AtomicU64::new(0),
            details: OnceLock::new(),
            details_asked: AtomicBool::new(false),
        }
    }

    /// The process that started this one, the one that started that, etc.
    pub fn ancestors(&self) -> &[Arc<Id>] {
        self.ancestors.get().map_or(&[], Vec::as_slice)
    }

    /// The program that started this one. Copies of the same program are
    /// skipped: that a browser starts itself says nothing.
    pub fn starter(&self) -> Option<&Arc<Id>> {
        self.ancestors().iter().find(|a| !a.name.eq_ignore_ascii_case(&self.id.name))
    }

    /// It was started by a process, but not one we know.
    pub fn starter_unknown(&self) -> bool {
        self.parent_pid != 0 && self.ancestors().is_empty()
    }

    /// Exit time (FILETIME), or None while the process runs.
    pub fn exited(&self) -> Option<u64> {
        Some(self.exited.load(Ordering::Relaxed)).filter(|&t| t != 0)
    }

    /// None until they have been read.
    pub fn details(&self) -> Option<&Details> {
        self.details.get()
    }

    fn set_exited(&self, time: u64) {
        let _ = self.exited.compare_exchange(0, time.max(1), Ordering::Relaxed, Ordering::Relaxed);
    }

    #[cfg(test)]
    pub fn for_test(pid: u32, name: &str, starters: &[&str]) -> Arc<Self> {
        let id = |pid, name: &str| Id { pid, name: name.into(), path: Some(format!("C:\\{name}")), started: 1 };
        let p = Self::new(id(pid, name), 0);
        let _ = p.ancestors.set(starters.iter().map(|n| Arc::new(id(1, n))).collect());
        Arc::new(p)
    }
}

/// Processes by ID: the latest one seen for each.
#[derive(Default)]
pub struct Table {
    procs: HashMap<u32, Arc<Proc>>,
    /// To the thread reading details, started when first needed.
    reader: Option<Sender<Arc<Proc>>>,
}

impl Table {
    pub fn get(&self, pid: u32) -> Option<Arc<Proc>> {
        let p = self.procs.get(&pid)?;
        self.resolve(p, MAX_ANCESTORS);
        Some(p.clone())
    }

    /// A process has started.
    pub fn started(&mut self, id: Id, parent_pid: u32) {
        let pid = id.pid;
        if let Some(old) = self.procs.get(&pid) {
            if old.parent_pid == parent_pid && same_start(old.id.started, id.started) {
                return; // known from the process list
            }
            if old.id.started > id.started && old.exited().is_none() {
                return; // late news of an earlier process with this ID
            }
            old.set_exited(id.started);
        }
        let p = Arc::new(Proc::new(id, parent_pid));
        self.resolve(&p, MAX_ANCESTORS);
        self.procs.insert(pid, p);
    }

    /// The process `pid` that started at `started` has exited.
    pub fn stopped(&mut self, pid: u32, started: u64, exited: u64) {
        if let Some(p) = self.procs.get(&pid).filter(|p| same_start(p.id.started, started)) {
            p.set_exited(exited);
        }
    }

    /// Bring the table in line with the current process list.
    pub fn sync(&mut self, list: &[ProcEntry]) {
        let live: HashSet<u32> = list.iter().map(|e| e.pid).collect();
        let now = now();
        for (_, p) in self.procs.iter().filter(|(pid, _)| !live.contains(pid)) {
            p.set_exited(now);
        }
        for e in list {
            let known = self.procs.get(&e.pid).is_some_and(|p| {
                p.exited().is_none() && p.id.name == e.name && p.parent_pid == e.parent_pid
            });
            if !known {
                let (path, started) = query(e.pid);
                self.started(Id { pid: e.pid, name: e.name.clone(), path, started }, e.parent_pid);
            }
        }
        // Parents can come after their children in the list.
        for p in self.procs.values() {
            self.resolve(p, MAX_ANCESTORS);
        }
    }

    /// Add processes that wrote but were not seen starting. Those gone by now
    /// are named by their ID.
    pub fn add_missing(&mut self, pids: &[u32], list: &[ProcEntry]) {
        for &pid in pids {
            if self.procs.contains_key(&pid) {
                continue;
            }
            let (path, started) = query(pid);
            let (name, parent) = match list.iter().find(|e| e.pid == pid) {
                Some(e) => (e.name.clone(), e.parent_pid),
                None => match &path {
                    Some(p) => (base_name(p).to_string(), 0),
                    None if pid == 4 => ("System".into(), 0),
                    None => (format!("process {pid}"), 0),
                },
            };
            self.started(Id { pid, name, path, started }, parent);
        }
    }

    /// Have the details of a writing process read, once, in the background.
    pub fn want_details(&mut self, p: &Arc<Proc>) {
        if p.details_asked.swap(true, Ordering::Relaxed) {
            return;
        }
        let reader = self.reader.get_or_insert_with(|| {
            let (tx, rx) = mpsc::channel();
            // Without the thread the details just stay unknown.
            let _ = std::thread::Builder::new().name("process-details".into()).spawn(move || read_details(rx));
            tx
        });
        let _ = reader.send(p.clone());
    }

    /// Fill in who started `p`, if that is known by now.
    fn resolve(&self, p: &Arc<Proc>, depth: usize) {
        if depth == 0 || p.ancestors.get().is_some() {
            return;
        }
        let Some(parent) = self.procs.get(&p.parent_pid).filter(|q| is_parent(q, p)) else { return };
        self.resolve(parent, depth - 1);
        let mut chain = vec![parent.id.clone()];
        chain.extend(parent.ancestors().iter().take(MAX_ANCESTORS - 1).cloned());
        let _ = p.ancestors.set(chain);
    }
}

/// Is `q`, which has the ID of `p`'s parent, really the parent? Windows
/// reuses IDs, so it may be a later process, or one that was gone before.
fn is_parent(q: &Arc<Proc>, p: &Arc<Proc>) -> bool {
    !Arc::ptr_eq(q, p)
        && q.id.started != 0
        && p.id.started != 0
        && q.id.started <= p.id.started
        && q.exited().is_none_or(|t| t.saturating_add(SAME_START) >= p.id.started)
}

fn same_start(a: u64, b: u64) -> bool {
    a != 0 && b != 0 && a.abs_diff(b) <= SAME_START
}

pub fn base_name(path: &str) -> &str {
    path.rsplit('\\').next().unwrap_or(path)
}

/// Current time as FILETIME.
fn now() -> u64 {
    // SAFETY: only returns a struct.
    filetime(unsafe { GetSystemTimeAsFileTime() })
}

fn filetime(t: FILETIME) -> u64 {
    (u64::from(t.dwHighDateTime) << 32) | u64::from(t.dwLowDateTime)
}

/// Handle of a process, for limited queries, closed when dropped.
struct Handle(HANDLE);

impl Handle {
    fn open(pid: u32) -> Option<Self> {
        // SAFETY: plain call; the result is owned by the new value.
        unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) }.ok().map(Self)
    }

    fn path(&self) -> Option<String> {
        let mut buf = vec![0u16; 32768];
        let mut len = buf.len() as u32;
        // SAFETY: the buffer's length is passed along.
        unsafe { QueryFullProcessImageNameW(self.0, PROCESS_NAME_WIN32, PWSTR(buf.as_mut_ptr()), &mut len) }.ok()?;
        // System and the like report no usable path.
        Some(String::from_utf16_lossy(&buf[..len as usize])).filter(|p| p.contains('\\'))
    }

    fn started(&self) -> u64 {
        let [mut created, mut exited, mut kernel, mut user] = [FILETIME::default(); 4];
        // SAFETY: four valid out pointers.
        match unsafe { GetProcessTimes(self.0, &mut created, &mut exited, &mut kernel, &mut user) } {
            Ok(()) => filetime(created),
            Err(_) => 0,
        }
    }

    fn command_line(&self) -> Option<String> {
        // A UNICODE_STRING followed by its text (at most 64 KiB); u64 for alignment.
        let mut buf = vec![0u64; (std::mem::size_of::<UNICODE_STRING>() + 65536).div_ceil(8)];
        let size = buf.len() * 8;
        let mut len = 0u32;
        // SAFETY: the buffer's size is passed along; on success it starts with
        // a UNICODE_STRING whose text is checked to lie inside the buffer.
        unsafe {
            NtQueryInformationProcess(self.0, ProcessCommandLineInformation, buf.as_mut_ptr() as *mut _, size as u32, &mut len)
                .ok()
                .ok()?;
            let s = &*(buf.as_ptr() as *const UNICODE_STRING);
            let start = (s.Buffer.0 as usize).checked_sub(buf.as_ptr() as usize)?;
            if start + usize::from(s.Length) > size {
                return None;
            }
            let text = String::from_utf16_lossy(std::slice::from_raw_parts(s.Buffer.0, usize::from(s.Length) / 2));
            Some(crate::alerts::truncate(text.trim(), MAX_COMMAND)).filter(|t| !t.is_empty())
        }
    }
}

impl Drop for Handle {
    fn drop(&mut self) {
        // SAFETY: we own the handle.
        unsafe {
            let _ = CloseHandle(self.0);
        }
    }
}

/// Path and start time of a running process, as far as they can be read.
fn query(pid: u32) -> (Option<String>, u64) {
    Handle::open(pid).map_or((None, 0), |h| (h.path(), h.started()))
}

/// Body of the thread that reads details. Ends when the table is dropped.
fn read_details(rx: Receiver<Arc<Proc>>) {
    // Compilers and the like start the same file over and over.
    let mut versions = HashMap::new();
    for p in rx {
        // Not of a later process that got the same ID.
        let command_line = Handle::open(p.id.pid)
            .filter(|h| same_start(h.started(), p.id.started))
            .and_then(|h| h.command_line());
        let version = p.id.path.as_deref().and_then(|path| {
            let m = std::fs::metadata(path).ok()?;
            let key = (path.to_string(), m.len(), m.modified().ok());
            if versions.len() > 500 {
                versions.clear();
            }
            Some(versions.entry(key).or_insert_with(|| read_version(path)).clone())
        });
        let _ = p.details.set(Details { command_line, version: version.unwrap_or_default() });
    }
}

/// The version resource of a file; empty if it has none.
fn read_version(path: &str) -> Version {
    let path = HSTRING::from(path);
    // SAFETY: the buffer has the size asked for, and values are read only
    // inside the ranges VerQueryValueW returns for it.
    unsafe {
        let size = GetFileVersionInfoSizeW(&path, None);
        if size == 0 {
            return Version::default();
        }
        let mut buf = vec![0u64; (size as usize).div_ceil(8)];
        if GetFileVersionInfoW(&path, None, size, buf.as_mut_ptr() as *mut _).is_err() {
            return Version::default();
        }
        let value = |key: &str| -> Option<(*const u16, usize)> {
            let mut p = std::ptr::null_mut();
            let mut len = 0u32;
            let ok = VerQueryValueW(buf.as_ptr() as *const _, &HSTRING::from(key), &mut p, &mut len).as_bool();
            (ok && !p.is_null() && len > 0).then_some((p as *const u16, len as usize))
        };
        // Language and code page of the first translation (length in bytes).
        let table = match value("\\VarFileInfo\\Translation") {
            Some((p, len)) if len >= 4 => format!("{:04x}{:04x}", p.read_unaligned(), p.add(1).read_unaligned()),
            _ => "040904b0".to_string(),
        };
        let text = |name: &str| -> Option<String> {
            let (p, len) = value(&format!("\\StringFileInfo\\{table}\\{name}"))?;
            let s = String::from_utf16_lossy(std::slice::from_raw_parts(p, len));
            let s = s.split('\0').next().unwrap_or_default().trim();
            (!s.is_empty()).then(|| crate::alerts::truncate(s, 200))
        };
        Version {
            description: text("FileDescription"),
            product: text("ProductName"),
            company: text("CompanyName"),
            version: text("FileVersion"),
        }
    }
}

/// "\Device\HarddiskVolume3\x.exe" → "C:\x.exe". Paths on volumes without a
/// drive letter stay as they are; None if it is no path at all.
pub fn win32_path(image: &str) -> Option<String> {
    if !image.contains('\\') {
        return None; // e.g. "Registry"
    }
    if let Some(share) = strip_device(image, "\\Device\\Mup") {
        return Some(format!("\\{share}"));
    }
    // SAFETY: plain query.
    let drives = unsafe { GetLogicalDrives() };
    for i in (0..26u8).filter(|i| drives & (1 << i) != 0) {
        let letter = char::from(b'A' + i);
        let mut buf = [0u16; 512];
        // SAFETY: valid string and buffer.
        let n = unsafe { QueryDosDeviceW(&HSTRING::from(format!("{letter}:")), Some(&mut buf)) };
        if n == 0 {
            continue;
        }
        let end = buf.iter().position(|&c| c == 0).unwrap_or(0);
        let device = String::from_utf16_lossy(&buf[..end]);
        if let Some(rest) = strip_device(image, &device) {
            return Some(format!("{letter}:{rest}"));
        }
    }
    Some(image.to_string())
}

/// The part of `path` after `device`, starting with its backslash.
fn strip_device<'a>(path: &'a str, device: &str) -> Option<&'a str> {
    let head = path.get(..device.len())?;
    let rest = &path[device.len()..];
    (!device.is_empty() && head.eq_ignore_ascii_case(device) && rest.starts_with('\\')).then_some(rest)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, Instant};

    const SEC: u64 = 10_000_000;

    fn id(pid: u32, name: &str, started: u64) -> Id {
        Id { pid, name: name.into(), path: None, started }
    }

    fn names(p: &Proc) -> Vec<&str> {
        p.ancestors().iter().map(|a| a.name.as_str()).collect()
    }

    #[test]
    fn starters_survive_their_exit() {
        let mut t = Table::default();
        t.started(id(1, "explorer.exe", SEC), 99);
        t.started(id(2, "installer.exe", 2 * SEC), 1);
        t.started(id(3, "setup.tmp", 3 * SEC), 2);
        t.stopped(2, 2 * SEC, 4 * SEC);
        t.started(id(2, "other.exe", 5 * SEC), 1); // reuses the ID
        assert_eq!(names(&t.get(3).unwrap()), ["installer.exe", "explorer.exe"]);
        assert_eq!(names(&t.get(2).unwrap()), ["explorer.exe"]);
        t.started(id(2, "older.exe", 4 * SEC), 1); // reported late
        assert_eq!(t.get(2).unwrap().id.name, "other.exe");
    }

    #[test]
    fn a_reused_id_is_not_the_parent() {
        let mut t = Table::default();
        // Started after the "child".
        t.started(id(1, "late.exe", 9 * SEC), 0);
        t.started(id(2, "a.exe", 5 * SEC), 1);
        assert!(names(&t.get(2).unwrap()).is_empty());
        // Gone before the "child" started.
        t.started(id(3, "early.exe", SEC), 0);
        t.stopped(3, SEC, 2 * SEC);
        t.started(id(4, "b.exe", 5 * SEC), 3);
        assert!(names(&t.get(4).unwrap()).is_empty());
    }

    #[test]
    fn a_parent_reported_late_is_found() {
        let mut t = Table::default();
        t.started(id(2, "child.exe", 2 * SEC), 1);
        assert!(names(&t.get(2).unwrap()).is_empty());
        t.started(id(1, "parent.exe", SEC), 0);
        assert_eq!(names(&t.get(2).unwrap()), ["parent.exe"]);
    }

    #[test]
    fn chains_are_bounded() {
        let mut t = Table::default();
        for i in 1..50 {
            t.started(id(i, &format!("{i}.exe"), u64::from(i) * SEC), i - 1);
        }
        let p = t.get(49).unwrap();
        assert_eq!(p.ancestors().len(), MAX_ANCESTORS);
        assert_eq!(p.ancestors()[0].name, "48.exe");
    }

    #[test]
    fn starter_skips_copies_of_the_program() {
        let p = Proc::for_test(5, "chrome.exe", &["Chrome.exe", "explorer.exe"]);
        assert_eq!(p.starter().unwrap().name, "explorer.exe");
        assert!(Proc::for_test(5, "chrome.exe", &["chrome.exe"]).starter().is_none());
    }

    #[test]
    fn translates_device_paths() {
        assert_eq!(win32_path("Registry"), None);
        assert_eq!(win32_path("\\Device\\Mup\\srv\\share\\a.exe").unwrap(), "\\\\srv\\share\\a.exe");
        assert_eq!(win32_path("\\Device\\NoSuch\\a.exe").unwrap(), "\\Device\\NoSuch\\a.exe");
        assert_eq!(strip_device("\\Device\\HarddiskVolume12\\a", "\\Device\\HarddiskVolume1"), None);
        // The volume Windows is on, there and back.
        let mut buf = [0u16; 512];
        let n = unsafe { QueryDosDeviceW(windows::core::w!("C:"), Some(&mut buf)) };
        if n != 0 {
            let device = String::from_utf16_lossy(&buf[..buf.iter().position(|&c| c == 0).unwrap()]);
            assert_eq!(win32_path(&format!("{device}\\x\\a.exe")).unwrap(), "C:\\x\\a.exe");
        }
    }

    #[test]
    fn reads_this_process() {
        let mut t = Table::default();
        t.sync(&crate::monitor::list_processes().unwrap());
        let me = t.get(std::process::id()).unwrap();
        let exe = std::env::current_exe().unwrap();
        assert!(me.id.path.as_deref().unwrap().eq_ignore_ascii_case(exe.to_str().unwrap()));
        assert!(me.exited().is_none());
        assert!(!me.ancestors().is_empty());
        t.want_details(&me);
        let deadline = Instant::now() + Duration::from_secs(10);
        while me.details().is_none() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(me.details().unwrap().command_line.is_some());
        t.sync(&[]);
        assert!(me.exited().is_some());
    }

    #[test]
    fn reads_version_resources() {
        let dir = std::env::var("SystemRoot").unwrap();
        let v = read_version(&format!("{dir}\\System32\\cmd.exe"));
        assert_eq!(v.company.as_deref(), Some("Microsoft Corporation"));
        assert_eq!(read_version("C:\\no\\such\\file.exe"), Version::default());
    }
}
