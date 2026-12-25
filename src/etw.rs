//! "SSD only" write counting with Event Tracing for Windows (ETW).
//!
//! A real-time trace session receives one Microsoft-Windows-Kernel-File
//! event per write call, with the writing process and the file object. File
//! names come from the same provider's Create / NameCreate events, so each
//! write can be put on its volume; volumes are classified once by asking the
//! storage stack whether they incur a seek penalty (hard disks do, SSDs
//! don't). Process names, paths and parents come from
//! Microsoft-Windows-Kernel-Process start events, so writers that have exited
//! by the next tick are still known.
//!
//! Since Windows 11 22H2 the kernel does the work of CopyFile, and the System
//! process shows up as the writer. The program that asked for the copy is the
//! one that opened the file, so System's writes are charged to the opener.
//!
//! Counted: writes to volumes without seek penalty, and writes whose file
//! could not be identified (opened before the trace started), to be safe.
//! Not counted: hard disks, network shares (\Device\Mup), pipes and other
//! devices, and paging I/O (the cache flushing data already counted).
//!
//! Each cached write logs a fast-I/O event; when the fast path can't take it
//! (often on slow disks) the same write is logged again on the IRP path, from
//! the same thread with the same file, offset and size. That repeat is
//! skipped, so every write counts once.
//!
//! Needs administrator rights, which the tray app always has.

use crate::procinfo::{base_name, win32_path, Id, Proc, Table};
use anyhow::{bail, Result};
use std::collections::hash_map::Entry;
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread::JoinHandle;
use windows::core::{GUID, PCWSTR, PWSTR};
use windows::Win32::Foundation::{CloseHandle, ERROR_MORE_DATA};
use windows::Win32::Storage::FileSystem::{
    CreateFileW, FILE_FLAGS_AND_ATTRIBUTES, FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING,
};
use windows::Win32::System::Diagnostics::Etw::*;
use windows::Win32::System::Ioctl::{
    PropertyStandardQuery, StorageDeviceSeekPenaltyProperty, DEVICE_SEEK_PENALTY_DESCRIPTOR,
    IOCTL_STORAGE_QUERY_PROPERTY, STORAGE_PROPERTY_QUERY,
};
use windows::Win32::System::Threading::{
    GetCurrentThread, SetThreadPriority, THREAD_PRIORITY_ABOVE_NORMAL,
};
use windows::Win32::System::IO::DeviceIoControl;

const KERNEL_FILE: GUID = GUID::from_u128(0xEDD08927_9CC4_4E65_B970_C2560FB5C289);
const KERNEL_PROCESS: GUID = GUID::from_u128(0x22FB2CD6_0E7B_422B_A0C7_2FAD1FD0E716);
const FILE_KEYWORDS: u64 = 0x10 /* file names */ | 0x80 /* create */ | 0x200 /* write */;
const PROCESS_KEYWORDS: u64 = 0x10; // process start/stop
const EV_WRITE: u16 = 16;
const EV_PROCESS_START: u16 = 1;
const EV_PROCESS_STOP: u16 = 2;
const IRP_PAGING_IO: u64 = 0x2;
/// Process ID of System, i.e. the kernel.
const SYSTEM: u32 = 4;
/// How long System's writes to a file nobody was seen opening wait for that
/// event (event time, 100 ns units). Buffers are flushed every second.
const OPENER_WAIT: u64 = 2 * 10_000_000;
/// Name prefix of our trace sessions: "SsdWriteMon (user name)" for the tray
/// app, the same plus " watch" for `--watch`.
const SESSION_PREFIX: &str = "SsdWriteMon (";
/// File-object, file-key and thread maps are kept to about this size (two
/// generations: entries in use move to the new one).
const MAP_GENERATION: usize = 100_000;

/// Who a session belongs to. Starting a session stops an earlier one of the
/// same name, so the tray app and `--watch` need different names to run side
/// by side.
#[derive(Clone, Copy)]
pub enum Owner {
    Tray,
    Watch,
}

fn session_name(owner: Owner) -> String {
    let user = std::env::var("USERNAME").unwrap_or_default();
    match owner {
        Owner::Tray => format!("{SESSION_PREFIX}{user})"),
        Owner::Watch => format!("{SESSION_PREFIX}{user}) watch"),
    }
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

/// Data the consumer thread fills and `drain` reads.
#[derive(Default)]
struct Shared {
    /// Bytes counted per process ID since the last drain.
    bytes: HashMap<u32, u64>,
    /// Bytes of processes not yet known at the last drain.
    carry: HashMap<u32, u64>,
    /// From the process list and process start and stop events.
    procs: Table,
}

/// Running trace session and its consumer thread. Dropping it stops both.
pub struct WriteTrace {
    handle: CONTROLTRACE_HANDLE,
    name: Vec<u16>,
    shared: Arc<Mutex<Shared>>,
    /// Set once events stop coming, because the session was stopped.
    ended: Arc<AtomicBool>,
    consumer: Option<JoinHandle<()>>,
}

impl WriteTrace {
    pub fn start(owner: Owner) -> Result<Self> {
        let name = wide(&session_name(owner));
        // A session left behind by a copy that was killed.
        let _ = stop_session(&name);
        let mut props = Props::new();
        let mut handle = CONTROLTRACE_HANDLE::default();
        // SAFETY: props is a correctly sized, initialized properties block.
        let r = unsafe { StartTraceW(&mut handle, PCWSTR(name.as_ptr()), props.ptr()) };
        if r.0 != 0 {
            bail!("could not start the trace session ({})", windows::core::Error::from(r.to_hresult()).message());
        }
        let enable = |guid: &GUID, keywords: u64| {
            // SAFETY: valid session handle and provider GUID.
            let r = unsafe {
                EnableTraceEx2(handle, guid, EVENT_CONTROL_CODE_ENABLE_PROVIDER.0, 5, keywords, 0, 0, None)
            };
            match r.0 {
                0 => Ok(()),
                5 => Err(anyhow::anyhow!("needs administrator rights")),
                e => Err(anyhow::anyhow!("could not enable a trace provider (error {e})")),
            }
        };
        let shared = Arc::new(Mutex::new(Shared::default()));
        let ended = Arc::new(AtomicBool::new(false));
        let mut trace = Self {
            handle,
            name,
            shared: shared.clone(),
            ended: ended.clone(),
            consumer: None,
        };
        enable(&KERNEL_PROCESS, PROCESS_KEYWORDS)?;
        // Once starts are reported, so that no process falls in between.
        if let Ok(list) = crate::monitor::list_processes() {
            lock(&trace.shared).procs.sync(&list);
        }
        enable(&KERNEL_FILE, FILE_KEYWORDS)?;

        let logger = trace.name.clone();
        let (ready_tx, ready_rx) = std::sync::mpsc::channel();
        trace.consumer = Some(
            std::thread::Builder::new()
                .name("etw-consumer".into())
                .spawn(move || consume(logger, shared, ended, ready_tx))?,
        );
        match ready_rx.recv() {
            Ok(Ok(())) => Ok(trace),
            Ok(Err(e)) => Err(e),
            Err(_) => bail!("trace consumer stopped"),
        }
    }

    /// False once the session has been stopped from outside (another tool, or
    /// another copy using the same name): no more writes will be counted.
    pub fn running(&self) -> bool {
        !self.ended.load(Ordering::Relaxed)
    }

    /// Events and event buffers Windows has dropped since the session started,
    /// because they came faster than they were read. Only good for telling
    /// that something was missed. `None` if the session can't be queried.
    pub fn lost(&self) -> Option<u64> {
        let mut props = Props::new();
        // SAFETY: our own session handle and a valid properties block, which
        // the call fills in.
        unsafe {
            let r = ControlTraceW(self.handle, PCWSTR(self.name.as_ptr()), props.ptr(), EVENT_TRACE_CONTROL_QUERY);
            if r.0 != 0 {
                return None;
            }
            let p = &*props.ptr();
            Some(u64::from(p.EventsLost) + u64::from(p.RealTimeBuffersLost))
        }
    }

    /// Bytes counted per process since the previous call.
    ///
    /// Events from different CPUs arrive in separate batches, so a write can
    /// come before the start event of its process. Bytes of a process not
    /// known yet wait one call; after that it is looked up.
    pub fn drain(&self) -> Vec<(Arc<Proc>, u64)> {
        let (bytes, mut waited, unknown) = {
            let mut sh = lock(&self.shared);
            let sh = &mut *sh;
            let (known, new): (HashMap<u32, u64>, HashMap<u32, u64>) =
                std::mem::take(&mut sh.bytes).into_iter().partition(|(pid, _)| sh.procs.get(*pid).is_some());
            let waited = std::mem::replace(&mut sh.carry, new);
            let unknown: Vec<u32> = waited.keys().copied().filter(|p| sh.procs.get(*p).is_none()).collect();
            (known, waited, unknown)
        };
        // Outside the lock, so that the consumer needn't wait for it.
        let list = if unknown.is_empty() { Vec::new() } else { crate::monitor::list_processes().unwrap_or_default() };
        let mut sh = lock(&self.shared);
        sh.procs.add_missing(&unknown, &list);
        for (pid, n) in bytes {
            *waited.entry(pid).or_default() += n;
        }
        let mut out = Vec::with_capacity(waited.len());
        for (pid, n) in waited {
            if let Some(p) = sh.procs.get(pid) {
                sh.procs.want_details(&p);
                out.push((p, n));
            }
        }
        out
    }
}

fn lock(shared: &Mutex<Shared>) -> MutexGuard<'_, Shared> {
    shared.lock().unwrap_or_else(|e| e.into_inner())
}

impl Drop for WriteTrace {
    fn drop(&mut self) {
        // If the session is gone already, its handle may belong to another one.
        if self.running() {
            let mut props = Props::new();
            // SAFETY: our own session handle; ProcessTrace then returns.
            unsafe {
                let _ = ControlTraceW(self.handle, PCWSTR(self.name.as_ptr()), props.ptr(), EVENT_TRACE_CONTROL_STOP);
            }
        }
        if let Some(t) = self.consumer.take() {
            let _ = t.join();
        }
    }
}

/// Stop this user's session of that kind (on exit, when the `WriteTrace`
/// isn't dropped).
pub fn stop_own_session(owner: Owner) {
    let _ = stop_session(&wide(&session_name(owner)));
}

/// Stop every user's session (uninstall). Returns how many were stopped.
pub fn stop_all_sessions() -> usize {
    // 64 is the default session limit of Windows.
    all_session_names(64)
        .iter()
        .filter(|n| n.starts_with(SESSION_PREFIX))
        .filter(|n| stop_session(&wide(n)).is_ok())
        .count()
}

/// Names of all trace sessions on the system, ours and others'. Starts with
/// room for `room` sessions and makes more as needed: the limit can be raised
/// in the registry. Not more than needed from the start, as Windows versions
/// with a fixed limit reject larger arrays.
fn all_session_names(mut room: usize) -> Vec<String> {
    const MAX: usize = 1024; // Windows allows 256
    loop {
        let mut blocks: Vec<Props> = (0..room).map(|_| Props::new()).collect();
        let mut ptrs: Vec<*mut EVENT_TRACE_PROPERTIES> = blocks.iter_mut().map(|p| p.ptr()).collect();
        let mut count = 0u32;
        // SAFETY: `room` initialized property blocks with room for the names.
        let r = unsafe { QueryAllTracesW(&mut ptrs, &mut count) };
        if r == ERROR_MORE_DATA && room < MAX {
            room = (room * 2).min(MAX);
            continue;
        }
        // With ERROR_MORE_DATA the array is filled as far as it goes.
        if r.0 != 0 && r != ERROR_MORE_DATA {
            return Vec::new();
        }
        return blocks.iter().take(count as usize).map(|p| p.logger_name()).collect();
    }
}

fn stop_session(name: &[u16]) -> Result<()> {
    let mut props = Props::new();
    // SAFETY: stopping a session by name with a valid properties block.
    let r = unsafe {
        ControlTraceW(CONTROLTRACE_HANDLE::default(), PCWSTR(name.as_ptr()), props.ptr(), EVENT_TRACE_CONTROL_STOP)
    };
    if r.0 == 0 {
        Ok(())
    } else {
        bail!("error {}", r.0)
    }
}

/// EVENT_TRACE_PROPERTIES followed by room for the session name.
struct Props(Vec<u64>);

impl Props {
    const NAME_BYTES: usize = 1024;

    fn new() -> Self {
        let total = std::mem::size_of::<EVENT_TRACE_PROPERTIES>() + Self::NAME_BYTES;
        let mut v = vec![0u64; total.div_ceil(8)];
        let p = v.as_mut_ptr() as *mut EVENT_TRACE_PROPERTIES;
        // SAFETY: v is large enough and suitably aligned for the struct.
        unsafe {
            (*p).Wnode.BufferSize = total as u32;
            (*p).Wnode.Flags = WNODE_FLAG_TRACED_GUID;
            (*p).Wnode.ClientContext = 1; // QPC timestamps
            (*p).LogFileMode = EVENT_TRACE_REAL_TIME_MODE;
            (*p).BufferSize = 64; // KiB
            (*p).MinimumBuffers = 16;
            (*p).MaximumBuffers = 256; // 16 MiB, only used in bursts
            (*p).FlushTimer = 1; // second
            (*p).LoggerNameOffset = std::mem::size_of::<EVENT_TRACE_PROPERTIES>() as u32;
        }
        Self(v)
    }

    fn ptr(&mut self) -> *mut EVENT_TRACE_PROPERTIES {
        self.0.as_mut_ptr() as *mut EVENT_TRACE_PROPERTIES
    }

    fn logger_name(&self) -> String {
        let p = self.0.as_ptr() as *const u8;
        // SAFETY: the name, if any, lies inside the block and is terminated
        // (the block was zeroed).
        unsafe {
            let off = (*(p as *const EVENT_TRACE_PROPERTIES)).LoggerNameOffset as usize;
            if off == 0 || off >= self.0.len() * 8 {
                return String::new();
            }
            read_wstr(p.add(off), self.0.len() * 8 - off)
        }
    }
}

/// Read a NUL-terminated UTF-16 string of at most `max` bytes.
///
/// SAFETY: `p .. p + max` must be readable.
unsafe fn read_wstr(p: *const u8, max: usize) -> String {
    let mut v = Vec::new();
    let mut i = 0;
    while i + 1 < max {
        // SAFETY: inside the readable range, per the caller.
        let c = unsafe { u16::from_le_bytes([*p.add(i), *p.add(i + 1)]) };
        if c == 0 {
            break;
        }
        v.push(c);
        i += 2;
    }
    String::from_utf16_lossy(&v)
}

// ------------------------------------------------------------- consumer ---

/// Where an event's fields are, learnt once per event kind from TDH.
#[derive(Clone, Copy, Default)]
struct Layout {
    size: Option<usize>,
    flags: Option<usize>,
    offset: Option<usize>,
    file_key: Option<usize>,
    file_object: Option<usize>,
    file_name: Option<usize>,
    process_id: Option<usize>,
    parent_id: Option<usize>,
    create_time: Option<usize>,
    exit_time: Option<usize>,
    image_name: Option<usize>,
}

/// How to step over one field when its position depends on earlier
/// variable-length fields.
#[derive(Clone, Copy)]
enum Step {
    Fixed(usize),
    /// SID: 8 bytes + 4 per sub-authority (count in byte 1).
    Sid,
    /// NUL-terminated UTF-16 string.
    WStr,
    /// NUL-terminated 8-bit string.
    AStr,
    Unknown,
}

/// Map with two generations, so that it stays bounded while entries still
/// in use survive.
struct Recent<V: Copy> {
    new: HashMap<u64, V>,
    old: HashMap<u64, V>,
}

impl<V: Copy> Recent<V> {
    fn new() -> Self {
        Self { new: HashMap::new(), old: HashMap::new() }
    }
    fn insert(&mut self, k: u64, v: V) {
        if self.new.len() >= MAP_GENERATION {
            self.old = std::mem::take(&mut self.new);
        }
        self.new.insert(k, v);
    }
    fn get(&mut self, k: u64) -> Option<V> {
        if let Some(v) = self.new.get(&k) {
            return Some(*v);
        }
        let v = self.old.remove(&k)?;
        self.insert(k, v);
        Some(v)
    }
    fn remove(&mut self, k: u64) -> Option<V> {
        // Both, or an outdated value in `old` would come back.
        let old = self.old.remove(&k);
        self.new.remove(&k).or(old)
    }
}

/// What is known about an open file.
#[derive(Clone, Copy)]
struct Opened {
    /// Is it on an SSD?
    counted: bool,
    /// Process that opened it.
    opener: u32,
}

/// Open files, to tell for each write whether it counts and whose it is.
struct Files {
    by_object: Recent<Opened>,
    by_key: Recent<bool>,
    /// File object → time of the first and bytes of all System writes that
    /// came before any event about who opened the file.
    waiting: HashMap<u64, (u64, u64)>,
    /// Earliest time in `waiting`.
    oldest: u64,
}

impl Files {
    fn new() -> Self {
        Self { by_object: Recent::new(), by_key: Recent::new(), waiting: HashMap::new(), oldest: u64::MAX }
    }

    /// A file was opened at `time`. Returns the bytes System had already
    /// written to it, if they count: they are the opener's.
    fn opened(&mut self, object: u64, file: Opened, time: u64) -> Option<u64> {
        self.by_object.insert(object, file);
        match self.waiting.entry(object) {
            // Writes from before belong to an earlier file at this address.
            Entry::Occupied(w) if w.get().0 >= time => file.counted.then_some(w.remove().1),
            _ => None,
        }
    }

    /// Process to charge a write by `pid` to; None if it doesn't count, or
    /// not yet.
    fn write(&mut self, object: u64, key: Option<u64>, pid: u32, size: u64, time: u64) -> Option<u32> {
        if let Some(f) = self.by_object.get(object) {
            return f.counted.then_some(if pid == SYSTEM { f.opener } else { pid });
        }
        // Without the file's name: count, to be safe.
        if !key.and_then(|k| self.by_key.get(k)).unwrap_or(true) {
            return None;
        }
        if pid != SYSTEM {
            return Some(pid);
        }
        self.waiting.entry(object).or_insert((time, 0)).1 += size;
        self.oldest = self.oldest.min(time);
        None
    }

    /// Bytes that have waited long enough: the file was opened before the
    /// trace started, so they stay with System.
    fn overdue(&mut self, time: u64) -> u64 {
        if time <= self.oldest.saturating_add(OPENER_WAIT) {
            return 0;
        }
        let mut bytes = 0;
        self.oldest = u64::MAX;
        self.waiting.retain(|_, (since, n)| {
            let keep = time <= *since + OPENER_WAIT;
            if keep {
                self.oldest = self.oldest.min(*since);
            } else {
                bytes += *n;
            }
            keep
        });
        bytes
    }
}

struct Consumer {
    shared: Arc<Mutex<Shared>>,
    layouts: HashMap<(bool, u16, u8), Layout>,
    /// Field steps of process start events, to find ImageName.
    walks: HashMap<(bool, u16, u8), Vec<(String, Step)>>,
    /// Device ("\device\harddiskvolume3") → writes to it are counted.
    devices: HashMap<String, bool>,
    files: Files,
    /// Thread → last fast-I/O write (file object, offset, size).
    last_fast: Recent<(u64, u64, u64)>,
}

fn consume(
    logger: Vec<u16>,
    shared: Arc<Mutex<Shared>>,
    ended: Arc<AtomicBool>,
    ready: std::sync::mpsc::Sender<Result<()>>,
) {
    // Events are dropped if they aren't read in time, so go ahead of ordinary
    // threads when the CPU is busy. It needs very little CPU time.
    // SAFETY: pseudo-handle of the current thread.
    unsafe {
        let _ = SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_ABOVE_NORMAL);
    }
    let mut c = Box::new(Consumer {
        shared,
        layouts: HashMap::new(),
        walks: HashMap::new(),
        devices: HashMap::new(),
        files: Files::new(),
        last_fast: Recent::new(),
    });
    let mut logger = logger;
    let mut log = EVENT_TRACE_LOGFILEW {
        LoggerName: PWSTR(logger.as_mut_ptr()),
        Context: (&mut *c) as *mut Consumer as *mut _,
        ..Default::default()
    };
    log.Anonymous1.ProcessTraceMode = PROCESS_TRACE_MODE_REAL_TIME | PROCESS_TRACE_MODE_EVENT_RECORD;
    log.Anonymous2.EventRecordCallback = Some(on_event);
    // SAFETY: `log` and the consumer it points to outlive ProcessTrace,
    // which returns once the session is stopped.
    unsafe {
        let h = OpenTraceW(&mut log);
        if h.Value == u64::MAX {
            let _ = ready.send(Err(anyhow::anyhow!("could not open the trace session")));
            return;
        }
        let _ = ready.send(Ok(()));
        let _ = ProcessTrace(&[h], None, None);
        ended.store(true, Ordering::Relaxed);
        let _ = CloseTrace(h);
    }
    drop(c);
}

unsafe extern "system" fn on_event(ev: *mut EVENT_RECORD) {
    // SAFETY: ETW passes a valid record; UserContext is the Consumer that
    // `consume` keeps alive, used only from this (the consumer) thread.
    let (ev, c) = unsafe { (&*ev, &mut *((*ev).UserContext as *mut Consumer)) };
    c.event(ev);
}

impl Consumer {
    fn event(&mut self, ev: &EVENT_RECORD) {
        let h = &ev.EventHeader;
        let file = h.ProviderId == KERNEL_FILE;
        if !file && h.ProviderId != KERNEL_PROCESS {
            return;
        }
        let key = (file, h.EventDescriptor.Id, h.EventDescriptor.Version);
        let lay = match self.layouts.get(&key) {
            Some(l) => *l,
            None => {
                let (l, walk) = learn_layout(ev);
                self.layouts.insert(key, l);
                self.walks.insert(key, walk);
                l
            }
        };
        let data = ev.UserData as *const u8;
        let len = usize::from(ev.UserDataLength);
        let ptr = if u32::from(h.Flags) & EVENT_HEADER_FLAG_32_BIT_HEADER != 0 { 4 } else { 8 };
        let rd = |o: Option<usize>, n: usize| -> Option<u64> {
            let o = o?;
            if o + n > len {
                return None;
            }
            let mut b = [0u8; 8];
            // SAFETY: o + n <= UserDataLength.
            unsafe { std::ptr::copy_nonoverlapping(data.add(o), b.as_mut_ptr(), n) };
            Some(u64::from_le_bytes(b))
        };
        let text = |o: Option<usize>| -> Option<String> {
            let o = o.filter(|&o| o < len)?;
            // SAFETY: reads stay inside UserData.
            Some(unsafe { read_wstr(data.add(o), len - o) })
        };

        let time = h.TimeStamp as u64;
        let overdue = self.files.overdue(time);
        if overdue > 0 {
            self.charge(SYSTEM, overdue);
        }

        if !file {
            let started = rd(lay.create_time, 8).unwrap_or(0);
            let Some(pid) = rd(lay.process_id, 4).map(|p| p as u32) else { return };
            if h.EventDescriptor.Id == EV_PROCESS_START {
                let image_at = lay.image_name.or_else(|| self.walks.get(&key).and_then(|w| walk_to(w, "ImageName", data, len)));
                if let Some(image) = text(image_at) {
                    let id = Id { pid, name: base_name(&image).to_string(), path: win32_path(&image), started };
                    let parent = rd(lay.parent_id, 4).unwrap_or(0) as u32;
                    lock(&self.shared).procs.started(id, parent);
                }
            } else if h.EventDescriptor.Id == EV_PROCESS_STOP {
                let exited = rd(lay.exit_time, 8).filter(|&t| t != 0).unwrap_or(time);
                lock(&self.shared).procs.stopped(pid, started, exited);
            }
            return;
        }

        if let Some(name) = text(lay.file_name) {
            // Create / NameCreate: remember where this file lives, and who
            // opened it.
            let counted = self.counted(&name);
            if let Some(k) = rd(lay.file_object, ptr) {
                if let Some(n) = self.files.opened(k, Opened { counted, opener: h.ProcessId }, time) {
                    self.charge(h.ProcessId, n);
                }
            }
            if let Some(k) = rd(lay.file_key, ptr) {
                self.files.by_key.insert(k, counted);
            }
            return;
        }
        if h.EventDescriptor.Id != EV_WRITE {
            return;
        }
        let flags = rd(lay.flags, 4).unwrap_or(0);
        if flags & IRP_PAGING_IO != 0 {
            return;
        }
        let size = rd(lay.size, 4).unwrap_or(0);
        let object = rd(lay.file_object, ptr).unwrap_or(0);
        let this = (object, rd(lay.offset, 8).unwrap_or(0), size);
        if flags == 0 {
            self.last_fast.insert(u64::from(h.ThreadId), this);
        } else if self.last_fast.remove(u64::from(h.ThreadId)) == Some(this) {
            return; // the fast path's write again, on the IRP path
        }
        if size == 0 {
            return;
        }
        if let Some(pid) = self.files.write(object, rd(lay.file_key, ptr), h.ProcessId, size, time) {
            self.charge(pid, size);
        }
    }

    fn charge(&self, pid: u32, bytes: u64) {
        let mut sh = lock(&self.shared);
        let sh = &mut *sh;
        match sh.bytes.entry(pid) {
            Entry::Occupied(mut e) => *e.get_mut() += bytes,
            Entry::Vacant(e) => {
                e.insert(bytes);
                // Now rather than at the next drain: it may be gone by then.
                if let Some(p) = sh.procs.get(pid) {
                    sh.procs.want_details(&p);
                }
            }
        }
    }

    /// Are writes to the file `name` ("\Device\HarddiskVolume3\x\y")
    /// counted, i.e. is it on an SSD?
    fn counted(&mut self, name: &str) -> bool {
        let lower = name.to_ascii_lowercase();
        // "\device\<name>" is the device; the rest is the path.
        let device = match lower.match_indices('\\').nth(2) {
            Some((i, _)) => &lower[..i],
            None => lower.as_str(),
        };
        if let Some(&c) = self.devices.get(device) {
            return c;
        }
        let c = if !device.starts_with("\\device\\") || device == "\\device\\mup" {
            false // network shares and anything that isn't a device path
        } else {
            match seek_penalty(device) {
                Some(penalty) => !penalty,
                // Can't tell: count disk volumes, to be safe; skip pipes,
                // sockets, CD drives and the like.
                None => device.starts_with("\\device\\harddiskvolume"),
            }
        };
        self.devices.insert(device.to_string(), c);
        c
    }
}

/// Does the storage under this device incur a seek penalty (hard disk)?
fn seek_penalty(device: &str) -> Option<bool> {
    let path = wide(&format!("\\\\?\\GLOBALROOT{device}"));
    // SAFETY: opening a device for query only, closed below.
    unsafe {
        let h = CreateFileW(
            PCWSTR(path.as_ptr()),
            0,
            FILE_SHARE_READ | FILE_SHARE_WRITE,
            None,
            OPEN_EXISTING,
            FILE_FLAGS_AND_ATTRIBUTES(0),
            None,
        )
        .ok()?;
        let q = STORAGE_PROPERTY_QUERY {
            PropertyId: StorageDeviceSeekPenaltyProperty,
            QueryType: PropertyStandardQuery,
            ..Default::default()
        };
        let mut d = DEVICE_SEEK_PENALTY_DESCRIPTOR::default();
        let mut n = 0u32;
        let ok = DeviceIoControl(
            h,
            IOCTL_STORAGE_QUERY_PROPERTY,
            Some(&q as *const _ as *const _),
            std::mem::size_of_val(&q) as u32,
            Some(&mut d as *mut _ as *mut _),
            std::mem::size_of_val(&d) as u32,
            Some(&mut n),
            None,
        );
        let _ = CloseHandle(h);
        ok.ok()?;
        Some(d.IncursSeekPenalty != 0)
    }
}

/// Offset of field `name` in this event's data, stepping over the fields
/// before it.
fn walk_to(steps: &[(String, Step)], name: &str, data: *const u8, len: usize) -> Option<usize> {
    let byte = |i: usize| -> Option<u8> {
        // SAFETY: i < len, inside UserData.
        (i < len).then(|| unsafe { *data.add(i) })
    };
    let mut off = 0usize;
    for (n, step) in steps {
        if n == name {
            return (off < len).then_some(off);
        }
        off = match *step {
            Step::Fixed(k) => off + k,
            Step::Sid => off + 8 + 4 * usize::from(byte(off + 1)?),
            Step::WStr => {
                let mut i = off;
                while byte(i)? != 0 || byte(i + 1)? != 0 {
                    i += 2;
                }
                i + 2
            }
            Step::AStr => {
                let mut i = off;
                while byte(i)? != 0 {
                    i += 1;
                }
                i + 1
            }
            Step::Unknown => return None,
        };
    }
    None
}

/// Field offsets of an event, from its schema (TDH), plus how to step over
/// each field (for fields after a variable-length one).
fn learn_layout(ev: &EVENT_RECORD) -> (Layout, Vec<(String, Step)>) {
    let mut lay = Layout::default();
    let mut walk = Vec::new();
    let mut size = 0u32;
    // SAFETY: TDH fills a buffer of the size it asked for; all reads stay
    // inside it.
    unsafe {
        let _ = TdhGetEventInformation(ev, None, None, &mut size);
        if size == 0 {
            return (lay, walk);
        }
        let mut buf = vec![0u64; (size as usize).div_ceil(8)];
        let info = buf.as_mut_ptr() as *mut TRACE_EVENT_INFO;
        if TdhGetEventInformation(ev, None, Some(info), &mut size) != 0 {
            return (lay, walk);
        }
        let base = info as *const u8;
        let ptr = if u32::from(ev.EventHeader.Flags) & EVENT_HEADER_FLAG_32_BIT_HEADER != 0 { 4 } else { 8 };
        let props = std::slice::from_raw_parts(
            (*info).EventPropertyInfoArray.as_ptr(),
            (*info).TopLevelPropertyCount as usize,
        );
        let mut off = Some(0usize);
        for p in props {
            let name = read_wstr(base.add(p.NameOffset as usize), size as usize - p.NameOffset as usize);
            let in_type = p.Anonymous1.nonStructType.InType;
            let fixed = match in_type {
                3 | 4 => Some(1),
                5 | 6 => Some(2),
                7 | 8 | 11 | 13 | 20 => Some(4),
                9 | 10 | 12 | 17 | 21 => Some(8),
                15 => Some(16),
                16 => Some(ptr),
                _ => None,
            };
            let complex = p.Flags.0 & (PropertyStruct.0 | PropertyParamCount.0 | PropertyParamLength.0) != 0;
            let step = match (fixed, in_type, complex) {
                (_, _, true) => Step::Unknown,
                (Some(n), _, _) => Step::Fixed(n),
                (None, 1, _) => Step::WStr,
                (None, 2, _) => Step::AStr,
                (None, 19, _) => Step::Sid,
                _ => Step::Unknown,
            };
            walk.push((name.clone(), step));
            match name.as_str() {
                "IOSize" | "IoSize" => lay.size = off,
                "IOFlags" | "IoFlags" => lay.flags = off,
                "ByteOffset" => lay.offset = off,
                "FileKey" => lay.file_key = off,
                "FileObject" => lay.file_object = off,
                "FileName" if in_type == 1 => lay.file_name = off,
                "ProcessID" => lay.process_id = off,
                "ParentProcessID" => lay.parent_id = off,
                "CreateTime" => lay.create_time = off,
                "ExitTime" => lay.exit_time = off,
                "ImageName" if in_type == 1 => lay.image_name = off,
                _ => {}
            }
            off = match (off, fixed, complex) {
                (Some(o), Some(n), false) => Some(o + n),
                _ => None,
            };
        }
    }
    (lay, walk)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, Instant};

    #[test]
    fn tray_and_watch_sessions_differ() {
        let (tray, watch) = (session_name(Owner::Tray), session_name(Owner::Watch));
        assert_ne!(tray, watch);
        // Both must be found by stop_all_sessions (uninstall).
        assert!(tray.starts_with(SESSION_PREFIX) && watch.starts_with(SESSION_PREFIX));
    }

    #[test]
    fn session_query_makes_room() {
        // Windows itself always runs several sessions, so 1 is too few.
        assert!(all_session_names(1).len() > 1);
    }

    #[test]
    fn recent_stays_bounded() {
        let mut r = Recent::new();
        for k in 0..3 * MAP_GENERATION as u64 {
            r.insert(k, k);
        }
        assert!(r.new.len() + r.old.len() <= 2 * MAP_GENERATION);
        let last = 3 * MAP_GENERATION as u64 - 1;
        assert_eq!(r.remove(last), Some(last));
        assert_eq!(r.remove(last), None);
    }

    #[test]
    fn recent_removes_outdated_values_too() {
        let mut r = Recent::new();
        r.old.insert(1, 10);
        r.insert(1, 20);
        assert_eq!(r.remove(1), Some(20));
        assert_eq!(r.remove(1), None);
    }

    const SSD: Opened = Opened { counted: true, opener: 100 };
    const HDD: Opened = Opened { counted: false, opener: 100 };

    #[test]
    fn system_writes_go_to_the_opener() {
        let mut f = Files::new();
        assert_eq!(f.opened(1, SSD, 10), None);
        assert_eq!(f.write(1, None, SYSTEM, 5, 20), Some(100));
        // A process writing for itself, e.g. with an inherited handle.
        assert_eq!(f.write(1, None, 200, 5, 20), Some(200));
        f.opened(1, HDD, 30);
        assert_eq!(f.write(1, None, SYSTEM, 5, 40), None);
        f.opened(2, Opened { counted: true, opener: SYSTEM }, 30);
        assert_eq!(f.write(2, None, SYSTEM, 5, 40), Some(SYSTEM));
    }

    #[test]
    fn system_writes_wait_for_a_late_open_event() {
        let mut f = Files::new();
        assert_eq!(f.write(1, None, SYSTEM, 5, 20), None);
        assert_eq!(f.write(1, None, SYSTEM, 6, 21), None);
        assert_eq!(f.opened(1, SSD, 10), Some(11));
        assert_eq!(f.write(2, None, SYSTEM, 5, 20), None);
        assert_eq!(f.opened(2, HDD, 10), None);
        assert_eq!(f.overdue(20 + 2 * OPENER_WAIT), 0);
    }

    #[test]
    fn system_keeps_writes_without_an_opener() {
        let mut f = Files::new();
        f.write(1, None, SYSTEM, 5, 100);
        f.write(2, None, SYSTEM, 7, 200);
        // Opened after the write: another file at the same address.
        assert_eq!(f.opened(1, SSD, 150), None);
        assert_eq!(f.overdue(100 + OPENER_WAIT), 0);
        assert_eq!(f.overdue(101 + OPENER_WAIT), 5);
        assert_eq!(f.overdue(201 + OPENER_WAIT), 7);
        assert!(f.waiting.is_empty());
        // Known by its key to be on a hard disk; other processes don't wait.
        f.by_key.insert(9, false);
        assert_eq!(f.write(3, Some(9), SYSTEM, 5, 300), None);
        assert!(f.waiting.is_empty());
        assert_eq!(f.write(3, None, 200, 5, 300), Some(200));
    }

    /// Needs an admin terminal and the temporary folder on an SSD:
    /// `cargo test -- --ignored --test-threads=1` (the tests share a session).
    #[test]
    #[ignore = "needs administrator rights"]
    fn copies_are_charged_to_the_copying_process() {
        const MIB: usize = 1 << 20;
        let dir = std::env::temp_dir().join(format!("ssd-writemon-copy-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("big"), vec![7u8; 64 * MIB]).unwrap();
        std::fs::write(dir.join("small"), vec![7u8; 64 << 10]).unwrap();
        let trace = WriteTrace::start(Owner::Watch).unwrap();
        std::thread::sleep(Duration::from_millis(500));
        // std::fs::copy uses CopyFileEx, like Total Commander and Explorer.
        std::fs::copy(dir.join("big"), dir.join("big copy")).unwrap();
        for i in 0..256 {
            std::fs::copy(dir.join("small"), dir.join(format!("small copy {i}"))).unwrap();
        }
        let expected = 80 * MIB as u64;
        let mut by_name: HashMap<String, u64> = HashMap::new();
        let mut me = None;
        for _ in 0..5 {
            std::thread::sleep(Duration::from_secs(1));
            for (p, n) in trace.drain() {
                *by_name.entry(p.id.name.clone()).or_default() += n;
                if p.id.pid == std::process::id() {
                    me = Some(p);
                }
            }
        }
        drop(trace);
        std::fs::remove_dir_all(&dir).unwrap();
        println!("{by_name:?}");
        let me = me.expect("no writes charged to this process");
        let mine = by_name[&me.id.name];
        assert!(mine >= expected && mine < expected + expected / 10, "{mine} of {expected}: {by_name:?}");
        assert!(me.id.path.is_some() && !me.ancestors().is_empty());
    }

    /// Needs an admin terminal, like above: a process that is gone by the
    /// time it is looked at.
    #[test]
    #[ignore = "needs administrator rights"]
    fn exited_processes_keep_path_and_starter() {
        let trace = WriteTrace::start(Owner::Watch).unwrap();
        let dir = std::env::temp_dir().join(format!("ssd-writemon-gone-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let exe = dir.join("unpacked.exe");
        let cmd = std::env::var("ComSpec").unwrap();
        std::fs::copy(&cmd, &exe).unwrap();
        let status = std::process::Command::new(&exe)
            .args(["/d", "/c", "echo hello> out.txt"])
            .current_dir(&dir)
            .status()
            .unwrap();
        assert!(status.success());
        std::fs::remove_dir_all(&dir).unwrap();
        let mut found = None;
        for _ in 0..5 {
            std::thread::sleep(Duration::from_secs(1));
            found = found.or(trace.drain().into_iter().map(|(p, _)| p).find(|p| p.id.name == "unpacked.exe"));
        }
        let p = found.expect("its write was not seen");
        println!("{p:#?}");
        assert!(p.id.path.as_deref().unwrap().ends_with("\\unpacked.exe"));
        assert!(!p.id.path.as_deref().unwrap().starts_with("\\Device"));
        assert_eq!(p.ancestors()[0].pid, std::process::id());
        assert!(p.exited().is_some());
    }

    /// Needs an admin terminal: `cargo test -- --ignored --test-threads=1`. Uses the `--watch`
    /// session, so a running tray app is not disturbed.
    #[test]
    #[ignore = "needs administrator rights"]
    fn notices_that_the_session_was_stopped() {
        let trace = WriteTrace::start(Owner::Watch).unwrap();
        assert!(trace.running());
        assert!(trace.lost().is_some());
        stop_own_session(Owner::Watch);
        let deadline = Instant::now() + Duration::from_secs(10);
        while trace.running() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(50));
        }
        assert!(!trace.running());
        drop(trace);
        // And it can be started again.
        assert!(WriteTrace::start(Owner::Watch).unwrap().running());
    }
}
