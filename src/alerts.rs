//! Alert delivery: Windows toast notifications and the alert log file.

use crate::config::{Config, Sender};
use crate::engine::AppStat;
use crate::shortcut;
use std::fs::OpenOptions;
use std::io::Write;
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

/// Append one line per alert to `alerts.log` next to the config file.
pub fn log_breach(app: &AppStat, window: Duration) {
    let Ok(path) = Config::log_path() else { return };
    let Ok(mut f) = OpenOptions::new().create(true).append(true).open(path) else {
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

fn trim_float(v: f64) -> String {
    let s = format!("{v:.2}");
    s.trim_end_matches('0').trim_end_matches('.').to_string()
}

/// Local-time "YYYY-MM-DD HH:MM:SS" without pulling in a date crate.
fn timestamp() -> String {
    use windows::Win32::System::SystemInformation::GetLocalTime;
    // SAFETY: GetLocalTime only writes the returned struct.
    let t = unsafe { GetLocalTime() };
    format!(
        "{:04}-{:02}-{:02} {:02}:{:02}:{:02}",
        t.wYear, t.wMonth, t.wDay, t.wHour, t.wMinute, t.wSecond
    )
}

