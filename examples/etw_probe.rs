//! Benchmark probe: compares the CPU cost of the two ways to measure
//! per-process disk writes. Not part of the app.
//!
//!   etw_probe counters --stop <file> --out <file>
//!       the app's current method: every 2 s, read each process's
//!       cumulative write counter (GetProcessIoCounters)
//!   etw_probe etw --stop <file> --out <file>        (needs admin)
//!       ETW Microsoft-Windows-Kernel-File: one event per write, with the
//!       file, so each write can be put on its drive (SSD / HDD / network)
//!   etw_probe write --dir <dir> --mb <n> --chunk-kb <n>
//!       workload: write a file in chunks, flush, delete; prints own CPU
//!   etw_probe systimes
//!       prints system-wide idle/kernel/user time (100 ns units)
//!
//! Both monitors run until the --stop file exists, then write a report.

#[path = "../src/monitor.rs"]
#[allow(dead_code)]
mod monitor;

use std::cell::RefCell;
use std::collections::HashMap;
use std::io::Write;
use std::path::Path;
use std::time::{Duration, Instant};
use windows::core::{GUID, PCWSTR, PWSTR};
use windows::Win32::Foundation::{CloseHandle, FILETIME, HANDLE};
use windows::Win32::Storage::FileSystem::{
    CreateFileW, GetDriveTypeW, QueryDosDeviceW, FILE_FLAGS_AND_ATTRIBUTES, FILE_SHARE_READ,
    FILE_SHARE_WRITE, OPEN_EXISTING,
};
use windows::Win32::System::Diagnostics::Etw::*;
use windows::Win32::System::IO::DeviceIoControl;
use windows::Win32::System::Ioctl::{
    PropertyStandardQuery, StorageDeviceSeekPenaltyProperty, DEVICE_SEEK_PENALTY_DESCRIPTOR,
    IOCTL_STORAGE_QUERY_PROPERTY, STORAGE_PROPERTY_QUERY,
};
use windows::Win32::System::Threading::{
    GetCurrentProcess, GetProcessIoCounters, GetProcessTimes, GetSystemTimes, OpenProcess,
    QueryFullProcessImageNameW, IO_COUNTERS, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION,
};

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let opt = |k: &str| args.iter().position(|a| a == k).map(|i| args[i + 1].clone());
    match args.first().map(String::as_str) {
        Some("counters") => counters(&opt("--stop").unwrap(), &opt("--out").unwrap()),
        Some("etw") => etw(&opt("--stop").unwrap(), &opt("--out").unwrap()),
        Some("dump") => {
            let f = std::fs::File::create(opt("--dump").unwrap()).unwrap();
            *DUMP.lock().unwrap() = Some(std::io::BufWriter::new(f));
            etw(&opt("--stop").unwrap(), &opt("--out").unwrap());
            if let Some(mut f) = DUMP.lock().unwrap().take() {
                let _ = f.flush();
            }
        }
        Some("write") => write_load(
            &opt("--dir").unwrap(),
            opt("--mb").unwrap().parse().unwrap(),
            opt("--chunk-kb").unwrap().parse().unwrap(),
        ),
        Some("systimes") => {
            let (i, k, u) = systimes();
            println!("{i} {k} {u}");
        }
        _ => eprintln!("usage: see source"),
    }
}

fn ft(f: FILETIME) -> u64 {
    (u64::from(f.dwHighDateTime) << 32) | u64::from(f.dwLowDateTime)
}

/// Own CPU time (user + kernel), in milliseconds.
fn own_cpu_ms() -> f64 {
    let (mut c, mut e, mut k, mut u) = Default::default();
    unsafe {
        let _ = GetProcessTimes(GetCurrentProcess(), &mut c, &mut e, &mut k, &mut u);
    }
    (ft(k) + ft(u)) as f64 / 10_000.0
}

fn systimes() -> (u64, u64, u64) {
    let (mut i, mut k, mut u) = Default::default();
    unsafe {
        let _ = GetSystemTimes(Some(&mut i), Some(&mut k), Some(&mut u));
    }
    (ft(i), ft(k), ft(u))
}

fn wait_for(stop: &str) {
    while !Path::new(stop).exists() {
        std::thread::sleep(Duration::from_millis(100));
    }
}

// ---------------------------------------------------------------- counters

fn counters(stop: &str, out: &str) {
    let t0 = Instant::now();
    let cpu0 = own_cpu_ms();
    let mut first: HashMap<u32, (String, u64)> = HashMap::new();
    let mut last: HashMap<u32, u64> = HashMap::new();
    let mut samples = 0u32;
    let mut sample_cpu = 0.0;
    loop {
        let c = own_cpu_ms();
        let procs = monitor::sample_processes().unwrap_or_default();
        sample_cpu += own_cpu_ms() - c;
        samples += 1;
        for p in procs {
            if let Some(w) = p.write_bytes {
                first.entry(p.pid).or_insert((p.name, w));
                last.insert(p.pid, w);
            }
        }
        // Sleep 2 s, checking for the stop file.
        let next = Instant::now() + Duration::from_secs(2);
        while Instant::now() < next && !Path::new(stop).exists() {
            std::thread::sleep(Duration::from_millis(100));
        }
        if Path::new(stop).exists() {
            break;
        }
    }
    let mut top: Vec<(u64, &str)> = first
        .iter()
        .map(|(pid, (name, w0))| (last[pid] - w0, name.as_str()))
        .collect();
    top.sort_by(|a, b| b.0.cmp(&a.0));
    let mut f = std::fs::File::create(out).unwrap();
    let secs = t0.elapsed().as_secs_f64();
    let cpu = own_cpu_ms() - cpu0;
    writeln!(f, "method counters").unwrap();
    writeln!(f, "seconds {secs:.1}").unwrap();
    writeln!(f, "cpu_ms {cpu:.1}").unwrap();
    writeln!(f, "cpu_pct_of_one_core {:.4}", cpu / (secs * 1000.0) * 100.0).unwrap();
    writeln!(f, "samples {samples}  cpu_ms_per_sample {:.2}", sample_cpu / f64::from(samples)).unwrap();
    for (b, n) in top.iter().take(6) {
        writeln!(f, "  top {n:<28} {:>10.1} MiB (all drives)", *b as f64 / 1048576.0).unwrap();
    }
}

// --------------------------------------------------------------------- ETW

const KERNEL_FILE: GUID = GUID::from_u128(0xEDD08927_9CC4_4E65_B970_C2560FB5C289);
const KERNEL_PROCESS: GUID = GUID::from_u128(0x22FB2CD6_0E7B_422B_A0C7_2FAD1FD0E716);
const KW_FILENAME: u64 = 0x10;
const KW_CREATE: u64 = 0x80;
const KW_WRITE: u64 = 0x200;
const SESSION: PCWSTR = windows::core::w!("SsdWriteMon-Probe");

const SSD: usize = 0;
const HDD: usize = 1;
const NET: usize = 2;
const OTHER: usize = 3;
const UNKNOWN: usize = 4;
const BUCKETS: [&str; 5] = ["SSD", "HDD", "network", "other", "unknown file"];

/// Field offsets of one event (id, version), learnt once from TDH.
#[derive(Clone, Default)]
struct Layout {
    name: String,
    size: Option<usize>,
    flags: Option<usize>,
    file_key: Option<usize>,
    file_object: Option<usize>,
    file_name: Option<usize>,
    /// Every fixed-size top-level field: (name, offset, size).
    fields: Vec<(String, usize, usize)>,
}

#[derive(Default)]
struct State {
    layouts: HashMap<(u16, u8), Layout>,
    /// Volume device prefix ("\Device\HarddiskVolume3\") → bucket.
    volumes: Vec<(String, usize)>,
    by_key: HashMap<u64, usize>,
    by_object: HashMap<u64, usize>,
    /// pid → bytes per bucket (non-paging writes).
    writes: HashMap<u32, [u64; 5]>,
    paging: HashMap<u32, u64>,
    names: HashMap<u32, String>,
    events: HashMap<(u16, u8), u64>,
    proc_events: HashMap<(u16, u8), u64>,
    proc_layouts: HashMap<(u16, u8), String>,
    callback_ns: u128,
}

static DUMP: std::sync::Mutex<Option<std::io::BufWriter<std::fs::File>>> = std::sync::Mutex::new(None);

thread_local! {
    static STATE: RefCell<State> = RefCell::new(State::default());
}

fn wstr(p: *const u8, max: usize) -> String {
    let mut v = Vec::new();
    let mut i = 0;
    while i + 1 < max {
        let c = unsafe { u16::from_le_bytes([*p.add(i), *p.add(i + 1)]) };
        if c == 0 {
            break;
        }
        v.push(c);
        i += 2;
    }
    String::from_utf16_lossy(&v)
}

/// Is the volume behind drive `letter` on a disk without seek penalty?
fn is_ssd(letter: char) -> Option<bool> {
    let path: Vec<u16> = format!("\\\\.\\{letter}:\0").encode_utf16().collect();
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
        Some(d.IncursSeekPenalty == 0)
    }
}

fn volumes() -> Vec<(String, usize, String)> {
    let mut out = Vec::new();
    for l in 'A'..='Z' {
        let root: Vec<u16> = format!("{l}:\\\0").encode_utf16().collect();
        let t = unsafe { GetDriveTypeW(PCWSTR(root.as_ptr())) };
        if t != 2 && t != 3 {
            continue; // removable (2) and fixed (3) only
        }
        let dev: Vec<u16> = format!("{l}:\0").encode_utf16().collect();
        let mut buf = [0u16; 512];
        let n = unsafe { QueryDosDeviceW(PCWSTR(dev.as_ptr()), Some(&mut buf)) };
        if n == 0 {
            continue;
        }
        let target = String::from_utf16_lossy(&buf[..buf.iter().position(|&c| c == 0).unwrap_or(0)]);
        let bucket = match is_ssd(l) {
            Some(true) => SSD,
            Some(false) => HDD,
            None => OTHER,
        };
        out.push((format!("{target}\\").to_lowercase(), bucket, format!("{l}:")));
    }
    out
}

fn classify(st: &State, name: &str) -> usize {
    let lower = name.to_lowercase();
    if lower.starts_with("\\device\\mup\\") || lower.starts_with("\\device\\lanmanredirector\\") {
        return NET;
    }
    st.volumes
        .iter()
        .find(|(p, _)| lower.starts_with(p.as_str()))
        .map(|(_, b)| *b)
        .unwrap_or(OTHER)
}

fn learn_layout(ev: &EVENT_RECORD) -> Layout {
    let mut lay = Layout::default();
    let mut size = 0u32;
    unsafe {
        let _ = TdhGetEventInformation(ev, None, None, &mut size);
        if size == 0 {
            return lay;
        }
        let mut buf = vec![0u64; (size as usize).div_ceil(8)];
        let info = buf.as_mut_ptr() as *mut TRACE_EVENT_INFO;
        if TdhGetEventInformation(ev, None, Some(info), &mut size) != 0 {
            return lay;
        }
        let base = info as *const u8;
        let s = |off: u32| if off == 0 { String::new() } else { wstr(base.add(off as usize), 512) };
        lay.name = format!("{}/{}", s((*info).TaskNameOffset), s((*info).OpcodeNameOffset));
        let ptr = if u32::from(ev.EventHeader.Flags) & EVENT_HEADER_FLAG_32_BIT_HEADER != 0 { 4 } else { 8 };
        let props = std::slice::from_raw_parts(
            (*info).EventPropertyInfoArray.as_ptr(),
            (*info).TopLevelPropertyCount as usize,
        );
        let mut off = Some(0usize);
        for p in props {
            let name = s(p.NameOffset);
            let in_type = p.Anonymous1.nonStructType.InType;
            let fixed = match in_type {
                3 | 4 => Some(1),
                5 | 6 => Some(2),
                7 | 8 | 13 | 20 => Some(4),
                9 | 10 | 17 | 21 => Some(8),
                15 => Some(16),
                16 => Some(ptr),
                _ => None,
            };
            let structural = p.Flags.0 & (PropertyStruct.0 | PropertyParamCount.0 | PropertyParamLength.0) != 0;
            if let (Some(o), Some(n), false) = (off, fixed, structural) {
                lay.fields.push((name.clone(), o, n));
            }
            match name.as_str() {
                "IOSize" | "IoSize" | "Size" | "TransferSize" => lay.size = off,
                "IOFlags" | "IoFlags" => lay.flags = off,
                "FileKey" => lay.file_key = off,
                "FileObject" => lay.file_object = off,
                "FileName" if in_type == 1 => lay.file_name = off,
                _ => {}
            }
            off = match (off, fixed, structural) {
                (Some(o), Some(n), false) => Some(o + n),
                _ => None,
            };
        }
    }
    lay
}

unsafe extern "system" fn on_event(ev: *mut EVENT_RECORD) {
    let t = Instant::now();
    let ev = unsafe { &*ev };
    if ev.EventHeader.ProviderId == KERNEL_PROCESS {
        let id = (ev.EventHeader.EventDescriptor.Id, ev.EventHeader.EventDescriptor.Version);
        STATE.with(|st| {
            let mut st = st.borrow_mut();
            *st.proc_events.entry(id).or_default() += 1;
            if !st.proc_layouts.contains_key(&id) {
                let l = learn_layout(ev);
                let first = l.fields.iter().map(|(n, o, sz)| format!("{n}@{o}/{sz}")).collect::<Vec<_>>().join(" ");
                st.proc_layouts.insert(id, format!("{} [{}] len={}", l.name, first, ev.UserDataLength));
            }
        });
        return;
    }
    if ev.EventHeader.ProviderId != KERNEL_FILE {
        return;
    }
    let id = (ev.EventHeader.EventDescriptor.Id, ev.EventHeader.EventDescriptor.Version);
    STATE.with(|st| {
        let mut st = st.borrow_mut();
        *st.events.entry(id).or_default() += 1;
        if !st.layouts.contains_key(&id) {
            let l = learn_layout(ev);
            st.layouts.insert(id, l);
        }
        let lay = st.layouts[&id].clone();
        let data = ev.UserData as *const u8;
        let len = usize::from(ev.UserDataLength);
        let rd = |o: Option<usize>, n: usize| -> Option<u64> {
            let o = o?;
            if o + n > len {
                return None;
            }
            let mut b = [0u8; 8];
            unsafe { std::ptr::copy_nonoverlapping(data.add(o), b.as_mut_ptr(), n) };
            Some(u64::from_le_bytes(b))
        };
        let ptr = if u32::from(ev.EventHeader.Flags) & EVENT_HEADER_FLAG_32_BIT_HEADER != 0 { 4 } else { 8 };
        if let Some(o) = lay.file_name.filter(|&o| o < len) {
            let name = wstr(unsafe { data.add(o) }, len - o);
            let b = classify(&st, &name);
            if let Some(k) = rd(lay.file_key, ptr) {
                st.by_key.insert(k, b);
            }
            if let Some(k) = rd(lay.file_object, ptr) {
                st.by_object.insert(k, b);
            }
        } else if id.0 == 16 {
            // Write
            if let Some(f) = DUMP.lock().unwrap().as_mut() {
                if ev.EventHeader.ProcessId != std::process::id() {
                    let vals: Vec<String> = lay
                        .fields
                        .iter()
                        .map(|(n, o, sz)| format!("{n}={:#x}", rd(Some(*o), *sz).unwrap_or(0)))
                        .collect();
                    let _ = writeln!(f, "pid={} tid={} ts={} {}", ev.EventHeader.ProcessId,
                        ev.EventHeader.ThreadId, ev.EventHeader.TimeStamp, vals.join(" "));
                }
            }
            let size = rd(lay.size, 4).unwrap_or(0);
            let flags = rd(lay.flags, 4).unwrap_or(0);
            let pid = ev.EventHeader.ProcessId;
            if flags & 0x2 != 0 {
                *st.paging.entry(pid).or_default() += size; // IRP_PAGING_IO
            } else {
                let b = rd(lay.file_key, ptr)
                    .and_then(|k| st.by_key.get(&k).copied())
                    .or_else(|| rd(lay.file_object, ptr).and_then(|k| st.by_object.get(&k).copied()))
                    .unwrap_or(UNKNOWN);
                st.writes.entry(pid).or_default()[b] += size;
                if !st.names.contains_key(&pid) {
                    let n = proc_name(pid);
                    st.names.insert(pid, n);
                }
            }
        }
        st.callback_ns += t.elapsed().as_nanos();
    });
}

fn proc_name(pid: u32) -> String {
    unsafe {
        let Ok(h) = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) else {
            return format!("pid {pid}");
        };
        let mut buf = [0u16; 512];
        let mut n = buf.len() as u32;
        let ok = QueryFullProcessImageNameW(h, PROCESS_NAME_WIN32, PWSTR(buf.as_mut_ptr()), &mut n);
        let _ = CloseHandle(h);
        if ok.is_err() {
            return format!("pid {pid}");
        }
        let full = String::from_utf16_lossy(&buf[..n as usize]);
        full.rsplit('\\').next().unwrap_or(&full).to_string()
    }
}

fn etw(stop: &str, out: &str) {
    let vols = volumes();
    let t0 = Instant::now();
    let cpu0 = own_cpu_ms();
    let name_len = 64 * 2;
    let total = std::mem::size_of::<EVENT_TRACE_PROPERTIES>() + name_len;
    let mut buf = vec![0u64; total.div_ceil(8)];
    let props = buf.as_mut_ptr() as *mut EVENT_TRACE_PROPERTIES;
    let init = |props: *mut EVENT_TRACE_PROPERTIES| unsafe {
        std::ptr::write_bytes(props as *mut u8, 0, total);
        (*props).Wnode.BufferSize = total as u32;
        (*props).Wnode.Flags = WNODE_FLAG_TRACED_GUID;
        (*props).Wnode.ClientContext = 1;
        (*props).LogFileMode = EVENT_TRACE_REAL_TIME_MODE;
        (*props).BufferSize = 64;
        (*props).MinimumBuffers = 16;
        (*props).MaximumBuffers = 64;
        (*props).FlushTimer = 1;
        (*props).LoggerNameOffset = std::mem::size_of::<EVENT_TRACE_PROPERTIES>() as u32;
    };
    let mut handle = CONTROLTRACE_HANDLE::default();
    unsafe {
        init(props);
        let _ = ControlTraceW(CONTROLTRACE_HANDLE::default(), SESSION, props, EVENT_TRACE_CONTROL_STOP);
        init(props);
        let r = StartTraceW(&mut handle, SESSION, props);
        assert!(r.0 == 0, "StartTraceW failed: {}", r.0);
        let r = EnableTraceEx2(
            handle,
            &KERNEL_FILE,
            EVENT_CONTROL_CODE_ENABLE_PROVIDER.0,
            5,
            KW_FILENAME | KW_CREATE | KW_WRITE,
            0,
            0,
            None,
        );
        assert!(r.0 == 0, "EnableTraceEx2 failed: {}", r.0);
        let r = EnableTraceEx2(handle, &KERNEL_PROCESS, EVENT_CONTROL_CODE_ENABLE_PROVIDER.0, 5, 0x10, 0, 0, None);
        assert!(r.0 == 0, "EnableTraceEx2 (process) failed: {}", r.0);
    }
    let consumer = std::thread::spawn(move || {
        STATE.with(|st| st.borrow_mut().volumes = vols.iter().map(|(p, b, _)| (p.clone(), *b)).collect());
        let mut name: Vec<u16> = "SsdWriteMon-Probe\0".encode_utf16().collect();
        let mut log = EVENT_TRACE_LOGFILEW {
            LoggerName: PWSTR(name.as_mut_ptr()),
            ..Default::default()
        };
        log.Anonymous1.ProcessTraceMode = PROCESS_TRACE_MODE_REAL_TIME | PROCESS_TRACE_MODE_EVENT_RECORD;
        log.Anonymous2.EventRecordCallback = Some(on_event);
        unsafe {
            let h = OpenTraceW(&mut log);
            assert!(h.Value != u64::MAX, "OpenTraceW failed");
            let _ = ProcessTrace(&[h], None, None);
            let _ = CloseTrace(h);
        }
        (STATE.with(|st| std::mem::take(&mut *st.borrow_mut())), vols)
    });
    // Rundown: names of files opened before the session started.
    unsafe {
        let _ = EnableTraceEx2(handle, &KERNEL_FILE, EVENT_CONTROL_CODE_CAPTURE_STATE.0, 5, KW_FILENAME, 0, 0, None);
    }
    wait_for(stop);
    let (lost, rt_lost) = unsafe {
        init(props);
        let _ = ControlTraceW(handle, SESSION, props, EVENT_TRACE_CONTROL_STOP);
        ((*props).EventsLost, (*props).RealTimeBuffersLost)
    };
    let (st, vols) = consumer.join().unwrap();
    let secs = t0.elapsed().as_secs_f64();
    let cpu = own_cpu_ms() - cpu0;
    let mut f = std::fs::File::create(out).unwrap();
    writeln!(f, "method etw").unwrap();
    writeln!(f, "seconds {secs:.1}").unwrap();
    writeln!(f, "cpu_ms {cpu:.1}").unwrap();
    writeln!(f, "cpu_pct_of_one_core {:.4}", cpu / (secs * 1000.0) * 100.0).unwrap();
    let n: u64 = st.events.values().sum();
    writeln!(f, "events {n}  lost {lost}  realtime_buffers_lost {rt_lost}").unwrap();
    writeln!(f, "callback_cpu_ms {:.1}  per_event_us {:.2}", st.callback_ns as f64 / 1e6,
        st.callback_ns as f64 / 1e3 / n.max(1) as f64).unwrap();
    for (p, b, l) in &vols {
        writeln!(f, "volume {l} {p} {}", BUCKETS[*b]).unwrap();
    }
    let mut ev: Vec<_> = st.events.iter().collect();
    ev.sort();
    for (id, c) in ev {
        let l = st.layouts.get(id).cloned().unwrap_or_default();
        writeln!(f, "event {}v{} {:<28} {c}", id.0, id.1, l.name).unwrap();
    }
    let mut pe: Vec<_> = st.proc_events.iter().collect();
    pe.sort();
    for (id, c) in pe {
        writeln!(f, "process-event {}v{} x{c} {}", id.0, id.1, st.proc_layouts.get(id).cloned().unwrap_or_default()).unwrap();
    }
    let mut tot = [0u64; 5];
    for w in st.writes.values() {
        for i in 0..5 {
            tot[i] += w[i];
        }
    }
    for i in 0..5 {
        writeln!(f, "total {:<13} {:>10.1} MiB", BUCKETS[i], tot[i] as f64 / 1048576.0).unwrap();
    }
    writeln!(f, "total paging-io  {:>10.1} MiB (not counted)", st.paging.values().sum::<u64>() as f64 / 1048576.0).unwrap();
    let mut top: Vec<_> = st.writes.iter().map(|(p, w)| (w.iter().sum::<u64>(), *p, *w)).collect();
    top.sort_by(|a, b| b.0.cmp(&a.0));
    for (_, pid, w) in top.iter().take(8) {
        let name = st.names.get(pid).cloned().unwrap_or_default();
        let parts: Vec<String> = (0..5)
            .filter(|&i| w[i] > 0)
            .map(|i| format!("{} {:.1}", BUCKETS[i], w[i] as f64 / 1048576.0))
            .collect();
        writeln!(f, "  top {name:<24} pid {pid:<6} MiB: {}", parts.join(", ")).unwrap();
    }
}

// ---------------------------------------------------------------- workload

fn write_load(dir: &str, mb: u64, chunk_kb: usize) {
    std::fs::create_dir_all(dir).unwrap();
    let path = Path::new(dir).join(format!("bench-{}.bin", std::process::id()));
    let chunk: Vec<u8> = (0..chunk_kb * 1024).map(|i| (i * 7 + 13) as u8).collect();
    let n = mb * 1024 / chunk_kb as u64;
    let cpu0 = own_cpu_ms();
    let t0 = Instant::now();
    {
        let mut f = std::fs::File::create(&path).unwrap();
        for _ in 0..n {
            f.write_all(&chunk).unwrap();
        }
        f.sync_all().unwrap(); // FlushFileBuffers: really reach the disk
    }
    let wall = t0.elapsed().as_secs_f64();
    let cpu = own_cpu_ms() - cpu0;
    let mut io = IO_COUNTERS::default();
    unsafe {
        let _ = GetProcessIoCounters(GetCurrentProcess(), &mut io);
    }
    std::fs::remove_file(&path).unwrap();
    let _ = HANDLE::default();
    println!(
        "write dir={dir} mb={mb} chunk_kb={chunk_kb} writes={n} pid={} wall_s={wall:.2} cpu_ms={cpu:.0} counter_mib={:.1}",
        std::process::id(),
        io.WriteTransferCount as f64 / 1048576.0
    );
}
