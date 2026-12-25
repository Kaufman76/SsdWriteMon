//! Alert delivery: Windows toast notifications and the alert log file.

use crate::config::{Config, Sender};
use crate::engine::AppStat;
use crate::shortcut;
use std::fs::OpenOptions;
use std::io::Write;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

// Windows silently drops toasts sent under an AppUserModelID it does not
// know. Ours is declared by the Start-menu shortcut (see shortcut.rs); if that
// cannot be created, or the user picks it in the settings, toasts go out
// under Windows PowerShell's id, which is always registered.
const POWERSHELL_APP_ID: &str =
    r"{1AC14E77-02E7-4E5D-B744-2EB1AE5198B7}\WindowsPowerShell\v1.0\powershell.exe";

/// Whether toasts use our own id (true) or PowerShell's.
static OWN_ID: AtomicBool = AtomicBool::new(false);

/// Choose the sender from the config, creating the shortcut when needed.
/// Returns an error message if our own id was wanted but is unavailable.
pub fn init_sender(cfg: &Config) -> Option<String> {
    let (own, err) = match cfg.alert.sender {
        Sender::Powershell => (false, None),
        Sender::App => match shortcut::ensure() {
            Ok(()) => (true, None),
            Err(e) => (false, Some(format!("{e:#}"))),
        },
    };
    OWN_ID.store(own, Ordering::Relaxed);
    err
}

fn sender_label() -> &'static str {
    if OWN_ID.load(Ordering::Relaxed) {
        "SSD Write Monitor"
    } else {
        "Windows PowerShell"
    }
}

/// Send a toast for an app that breached the threshold.
pub fn notify_breach(app: &AppStat, cfg: &Config, window: Duration) {
    let body = format!(
        "Wrote {} in the last {} (avg {}/s).\nLimit: {} GiB per {} min.",
        human_bytes(app.volume_bytes),
        window_text(window),
        human_bytes(app.bytes_per_sec as u64),
        trim_float(cfg.alert.amount_gib),
        cfg.alert.interval_minutes,
    );
    show(&format!("Heavy SSD writes: {}", app.name), &body);
}

/// Send a test toast (menu item and `--notify-test`).
pub fn notify_test() {
    show(
        "SSD Write Monitor test",
        &format!(
            "If you can read this, alerts will reach you.\nSent as: {}",
            sender_label()
        ),
    );
}

/// Send a plain informational toast.
pub fn show(title: &str, body: &str) {
    let app_id = if OWN_ID.load(Ordering::Relaxed) {
        shortcut::APP_ID
    } else {
        POWERSHELL_APP_ID
    };
    let _ = notify_rust::Notification::new()
        .app_id(app_id)
        .summary(title)
        .body(body)
        .show();
}

/// When `alerts.log` grows past this size, its oldest lines are dropped ...
const MAX_LOG: u64 = 512 * 1024;
/// ... down to this size, so that it isn't rewritten on every alert.
const KEEP_LOG: usize = 256 * 1024;

/// Append one line per alert to `alerts.log` next to the config file.
pub fn log_breach(app: &AppStat, window: Duration) {
    let Ok(path) = Config::log_path() else { return };
    let Ok(mut f) = OpenOptions::new().create(true).append(true).open(&path) else {
        return;
    };
    let _ = writeln!(
        f,
        "{}  {}  wrote {} in {} ({}/s)",
        timestamp(),
        app.name,
        human_bytes(app.volume_bytes),
        window_text(window),
        human_bytes(app.bytes_per_sec as u64),
    );
    let len = f.metadata().map_or(0, |m| m.len());
    drop(f);
    if len > MAX_LOG {
        // The log stays as it is if this fails; the next alert tries again.
        let _ = trim_log(&path, KEEP_LOG);
    }
}

/// Keep only the newest whole lines of the log, at most `keep` bytes. The
/// new file replaces the old one in one step, so a crash can't lose both.
fn trim_log(path: &Path, keep: usize) -> std::io::Result<()> {
    let data = std::fs::read(path)?;
    // Own name per process: the tray app and `--watch` share the log.
    let tmp = path.with_extension(format!("log.{}.tmp", std::process::id()));
    let done = std::fs::write(&tmp, newest_lines(&data, keep)).and_then(|()| std::fs::rename(&tmp, path));
    if done.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    done
}

/// The last whole lines of `data` that fit in `keep` bytes.
fn newest_lines(data: &[u8], keep: usize) -> &[u8] {
    let Some(cut) = data.len().checked_sub(keep).filter(|&c| c > 0) else {
        return data;
    };
    // From one byte earlier, in case a line starts exactly at the cut.
    match data[cut - 1..].iter().position(|&b| b == b'\n') {
        Some(i) => &data[cut + i..],
        None => &[],
    }
}

/// "45 s" under a minute, otherwise whole minutes.
pub fn window_text(window: Duration) -> String {
    match window.as_secs() {
        s if s < 60 => format!("{} s", s.max(1)),
        s => format!("{} min", s / 60),
    }
}

pub fn human_bytes(b: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KiB", "MiB", "GiB", "TiB"];
    let mut v = b as f64;
    let mut u = 0;
    while v >= 1024.0 && u < UNITS.len() - 1 {
        v /= 1024.0;
        u += 1;
    }
    if u == 0 {
        format!("{b} B")
    } else {
        format!("{v:.1} {}", UNITS[u])
    }
}

/// Shorten `s` to at most `max` characters, ending in "…" if cut.
pub fn truncate(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        s.to_string()
    } else {
        format!("{}…", s.chars().take(max.saturating_sub(1)).collect::<String>())
    }
}

fn trim_float(v: f64) -> String {
    let s = format!("{v:.2}");
    s.trim_end_matches('0').trim_end_matches('.').to_string()
}

/// Local-time "YYYY-MM-DD HH:MM:SS" without pulling in a date crate.
fn timestamp() -> String {
    use windows::Win32::System::SystemInformation::GetLocalTime;
    // SAFETY: GetLocalTime only writes the returned struct.
    time_text(unsafe { GetLocalTime() })
}

/// The same for a FILETIME; None if it is 0 or no valid time.
pub fn local_time(filetime: u64) -> Option<String> {
    use windows::Win32::Foundation::{FILETIME, SYSTEMTIME};
    use windows::Win32::System::Time::{FileTimeToSystemTime, SystemTimeToTzSpecificLocalTime};
    if filetime == 0 {
        return None;
    }
    let ft = FILETIME { dwLowDateTime: filetime as u32, dwHighDateTime: (filetime >> 32) as u32 };
    let (mut utc, mut local) = (SYSTEMTIME::default(), SYSTEMTIME::default());
    // SAFETY: valid in and out pointers.
    unsafe {
        FileTimeToSystemTime(&ft, &mut utc).ok()?;
        SystemTimeToTzSpecificLocalTime(None, &utc, &mut local).ok()?;
    }
    Some(time_text(local))
}

fn time_text(t: windows::Win32::Foundation::SYSTEMTIME) -> String {
    format!(
        "{:04}-{:02}-{:02} {:02}:{:02}:{:02}",
        t.wYear, t.wMonth, t.wDay, t.wHour, t.wMinute, t.wSecond
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keeps_newest_whole_lines() {
        let log = b"one\ntwo\nthree\n";
        assert_eq!(newest_lines(log, 100), log);
        assert_eq!(newest_lines(log, log.len()), log);
        assert_eq!(newest_lines(log, 10), b"two\nthree\n"); // cut at a line start
        assert_eq!(newest_lines(log, 9), b"three\n"); // cut inside "two"
        assert_eq!(newest_lines(log, 3), b"");
        assert_eq!(newest_lines(log, 0), b"");
    }

    #[test]
    fn trims_the_log_file() {
        let dir = std::env::temp_dir().join(format!("ssd-writemon-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("alerts.log");
        std::fs::write(&path, "old\nč new\n").unwrap();
        trim_log(&path, 9).unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        let files = std::fs::read_dir(&dir).unwrap().count();
        std::fs::remove_dir_all(&dir).unwrap();
        assert_eq!(text, "č new\n");
        assert_eq!(files, 1, "temporary file left behind");
    }

    #[test]
    fn truncates_by_characters() {
        assert_eq!(truncate("žluťoučký", 9), "žluťoučký");
        assert_eq!(truncate("žluťoučký", 5), "žluť…");
    }
}
