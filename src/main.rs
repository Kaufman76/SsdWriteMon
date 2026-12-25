//! SsdWriteMon — per-application SSD write monitor.
//!
//! Modes:
//!   (default)        tray icon, always elevated; Windows notification when an
//!                    app writes more than the configured amount within the
//!                    configured interval
//!   --watch          headless console mode: print top writers + breaches
//!   --test           one-shot sampler self-test (Phase 1 harness)
//!   --print-config   write a default config file, unless there is one, and exit
//!   --notify-test    send a test notification and exit
//!   --uninstall      remove the Start-menu shortcut and the logon task
//!   --config <path>  use this config file instead of %APPDATA%\SsdWriteMon

// Release builds have no console window; CLI modes attach to the parent's.
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod alerts;
mod config;
mod elevation;
mod engine;
mod etw;
mod gui;
mod icon;
#[allow(dead_code)] // ico() is for build.rs
mod iconfile;
mod monitor;
mod procinfo;
mod registry;
mod shortcut;
mod system;
mod tray;

use alerts::{human_bytes, truncate};
use anyhow::{bail, Context, Result};
use config::Config;
use engine::Engine;
use std::time::{Duration, Instant};

const USAGE: &str = "\
Usage: ssd-writemon [--watch | --test | --print-config | --notify-test | --uninstall]
                    [--config <path>]

  (no mode)        run in the system tray, with administrator rights (default)
  --watch          print top writers and alerts to the console
  --test           sample process write counters 5 times and exit
  --print-config   write a default config file, unless there is one, and exit
  --notify-test    send a test notification and exit
  --uninstall      remove the Start-menu shortcut and the logon task
  --config <path>  use this config file instead of %APPDATA%\\SsdWriteMon\\config.toml";

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let tray_mode = is_tray_mode(&args);

    // Bad arguments come from a terminal, so report them there.
    if let Err(e) = parse_args(&args) {
        system::attach_parent_console();
        eprintln!("error: {e:#}\n\n{USAGE}");
        std::process::exit(2);
    }
    if !tray_mode {
        system::attach_parent_console();
    }
    if tray_mode {
        // Before any window exists, including the tray icon's.
        // SAFETY: process-wide setting, no pointers.
        unsafe {
            let _ = windows::Win32::UI::HiDpi::SetProcessDpiAwarenessContext(
                windows::Win32::UI::HiDpi::DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
            );
        }
    }
    if let Err(e) = run(&args, tray_mode) {
        let msg = format!("{e:#}");
        if tray_mode {
            error_box(&msg);
        } else {
            eprintln!("error: {msg}");
        }
        std::process::exit(1);
    }
}

/// The tray app runs unless an argument asks for something else.
fn is_tray_mode(args: &[String]) -> bool {
    !args
        .iter()
        .any(|a| matches!(a.as_str(), "--watch" | "--duration" | "--test" | "--print-config" | "--notify-test"
            | "--uninstall" | "--help" | "-h"
            | elevation::DELETE_TASK | elevation::REMOVE_ALL_TASKS | elevation::CLOSE_RUNNING
            | elevation::CREATE_TASK_FOR))
}

/// Validate arguments and apply `--config`.
fn parse_args(args: &[String]) -> Result<()> {
    let mut it = args.iter();
    while let Some(a) = it.next() {
        match a.as_str() {
            "--config" => match it.next() {
                Some(p) => Config::set_path_override(p.into()),
                None => bail!("--config needs a path"),
            },
            // Hidden, for tests: end --watch after this many seconds
            // (implies --watch).
            "--duration" => {
                if it.next().and_then(|s| s.parse::<u64>().ok()).is_none() {
                    bail!("--duration needs a number of seconds");
                }
            }
            "--watch" | "--test" | "--print-config" | "--notify-test" | "--uninstall" | "--help"
            | "-h" => {}
            elevation::FROM_TASK | elevation::ELEVATED | elevation::DELETE_TASK
            | elevation::REMOVE_ALL_TASKS | elevation::CLOSE_RUNNING => {}
            elevation::CREATE_TASK_FOR => {
                if it.next().is_none() || it.next().is_none() {
                    bail!("{} needs a user SID and name", elevation::CREATE_TASK_FOR);
                }
            }
            #[cfg(debug_assertions)]
            NO_ELEVATE => {}
            other => bail!("unknown argument {other:?}"),
        }
    }
    Ok(())
}

fn run(args: &[String], tray_mode: bool) -> Result<()> {
    if args.iter().any(|a| a == "--help" || a == "-h") {
        println!("{USAGE}");
        return Ok(());
    }
    if args.iter().any(|a| a == "--print-config") {
        let path = Config::path()?;
        if path.exists() {
            println!("{} already exists and was left unchanged (delete or rename it to get a default one)", path.display());
        } else {
            Config::default().save()?;
            println!("wrote default config to {}", path.display());
        }
        return Ok(());
    }
    if args.iter().any(|a| a == "--notify-test") {
        if let Some(e) = alerts::init_sender(&Config::load()?) {
            println!("own notification identity unavailable ({e}); using PowerShell's");
        }
        alerts::notify_test();
        println!("test notification sent");
        return Ok(());
    }
    // Run by the MSI on uninstall, as SYSTEM without a desktop: no UI.
    if args.iter().any(|a| a == elevation::REMOVE_ALL_TASKS) {
        etw::stop_all_sessions();
        return elevation::delete_all_tasks();
    }
    if let Some(i) = args.iter().position(|a| a == elevation::CREATE_TASK_FOR) {
        return elevation::create_task_for(&args[i + 1], &args[i + 2]);
    }
    if args.iter().any(|a| a == elevation::CLOSE_RUNNING) {
        return system::close_running_copies(Duration::from_secs(10));
    }
    // Helper run in an elevated child process by --uninstall.
    if args.iter().any(|a| a == elevation::DELETE_TASK) {
        return elevation::delete_task();
    }
    if args.iter().any(|a| a == "--uninstall") {
        shortcut::remove()?;
        system::remove_legacy_autostart()?;
        if elevation::task_exists() {
            println!("removing the elevated logon task (confirm the administrator prompt)…");
            if elevation::is_elevated() {
                elevation::delete_task()?;
            } else {
                elevation::run_elevated_and_wait(elevation::DELETE_TASK)?;
            }
        }
        println!(
            "removed the Start-menu shortcut and the logon task; settings and log are kept in {}",
            Config::dir()?.display()
        );
        return Ok(());
    }
    if args.iter().any(|a| a == "--test") {
        return test_mode();
    }
    if !tray_mode {
        return watch_mode();
    }

    // The tray app always runs elevated: without administrator rights it
    // cannot read the write counters of services and other users' processes.
    let handed_over = args
        .iter()
        .any(|a| a == elevation::FROM_TASK || a == elevation::ELEVATED);
    if !elevation::is_elevated() && !skip_elevation(args) {
        if handed_over {
            // Started to be elevated but is not (e.g. an account without
            // administrator rights): stop rather than relaunch in a loop.
            bail!("SSD Write Monitor needs administrator rights to monitor all processes.");
        }
        if system::single_instance().is_none() {
            // Already running: bring its window up.
            gui::signal_show();
            return Ok(());
        }
        // With "Start with Windows" on, the logon task starts us elevated
        // without a prompt (its instance starts hidden, so ask it to show
        // the window); otherwise ask via UAC.
        // The task must start this copy: after installing, an older task may
        // still point at a previous location. The elevated copy started via
        // UAC below then re-points the task.
        // The task can't pass on --config, so that always goes through UAC.
        let config = Config::path_override();
        if config.is_none()
            && elevation::task_exists()
            && elevation::task_runs_this_exe()
            && elevation::run_task().is_ok()
        {
            gui::wait_and_signal_show(Duration::from_secs(20));
            return Ok(());
        }
        let mut relaunch = elevation::ELEVATED.to_string();
        if let Some(path) = config {
            relaunch += &format!(" --config {}", elevation::quote_path(path));
        }
        return elevation::relaunch_elevated(&relaunch)
            .context("SSD Write Monitor needs administrator rights to monitor all processes");
    }

    let guard = if handed_over {
        // The instance that started us may still be shutting down.
        system::single_instance_wait(Duration::from_secs(20))
    } else {
        system::single_instance()
    };
    let Some(_guard) = guard else {
        // Already running: bring its window up.
        gui::signal_show();
        return Ok(());
    };
    // Earlier versions could start at logon via the Run key, which would
    // now only launch a copy that hands over again.
    let _ = system::remove_legacy_autostart();
    // Keep "Start with Windows" pointing at this copy of the program.
    if elevation::task_exists() && !elevation::task_runs_this_exe() {
        let _ = elevation::create_task();
    }
    // Started at logon: tray icon only. Started by the user: show the window.
    let from_task = args.iter().any(|a| a == elevation::FROM_TASK);
    tray::run(Config::load()?, !from_task)
}

/// Debug builds only: `--no-elevate` runs the tray app without administrator
/// rights (own processes only), for UI work without UAC prompts.
#[cfg(debug_assertions)]
const NO_ELEVATE: &str = "--no-elevate";

#[cfg(debug_assertions)]
fn skip_elevation(args: &[String]) -> bool {
    args.iter().any(|a| a == NO_ELEVATE)
}

#[cfg(not(debug_assertions))]
fn skip_elevation(_args: &[String]) -> bool {
    false
}

fn error_box(msg: &str) {
    use windows::core::HSTRING;
    use windows::Win32::UI::WindowsAndMessaging::{MessageBoxW, MB_ICONERROR, MB_OK};
    // SAFETY: plain modal message box with owned strings.
    unsafe {
        MessageBoxW(None, &HSTRING::from(msg), &HSTRING::from("SsdWriteMon"), MB_OK | MB_ICONERROR);
    }
}

/// Phase 1 harness: verify per-process write-byte sampling.
fn test_mode() -> Result<()> {
    use std::collections::HashMap;
    let mut prev: HashMap<u32, u64> = HashMap::new();

    // Which processes can this account read at all? (all but a few
    // protected ones when elevated, only the user's own otherwise)
    let samples = monitor::sample_processes(&monitor::list_processes()?);
    let mut hidden: Vec<&str> = samples
        .iter()
        .filter(|s| s.write_bytes.is_none())
        .map(|s| s.name.as_str())
        .collect();
    hidden.sort_unstable();
    hidden.dedup();
    println!(
        "readable: {} of {} processes; unreadable names ({}): {}",
        samples.iter().filter(|s| s.write_bytes.is_some()).count(),
        samples.len(),
        hidden.len(),
        hidden.join(", ")
    );

    for iter in 1..=5 {
        let samples = monitor::sample_processes(&monitor::list_processes()?);
        let mut rows: Vec<_> = samples
            .iter()
            .map(|s| {
                let cum = s.write_bytes.unwrap_or(0);
                let delta = cum.saturating_sub(prev.get(&s.pid).copied().unwrap_or(0));
                (s.pid, s.name.clone(), cum, delta)
            })
            .collect();
        rows.sort_by_key(|r| std::cmp::Reverse(r.3));
        let nonzero = rows.iter().filter(|r| r.2 > 0).count();
        println!("\n=== iter {iter}: {} procs, {nonzero} with cumulative>0 ===", rows.len());
        for (pid, name, cum, delta) in rows.iter().take(12) {
            println!(
                "  {pid:>7}  {:<28} cum={cum:>15}  delta={delta:>12}",
                truncate(name, 28)
            );
        }
        prev.clear();
        for s in &samples {
            prev.insert(s.pid, s.write_bytes.unwrap_or(0));
        }
        std::thread::sleep(Duration::from_secs(2));
    }
    Ok(())
}

/// Ctrl+C or a closed console ends `--watch` without dropping its trace, and
/// the session would keep running: stop it, then let the default handler end
/// the program.
unsafe extern "system" fn on_console_end(_event: u32) -> windows::core::BOOL {
    etw::stop_own_session(etw::Owner::Watch);
    false.into()
}

/// Console mode: run the engine and report writers + threshold breaches.
fn watch_mode() -> Result<()> {
    let cfg = Config::load()?;
    println!(
        "SsdWriteMon — threshold {:.1} GiB / {} min, sample {}s, whitelist {}",
        cfg.alert.amount_gib,
        cfg.alert.interval_minutes,
        cfg.sample_secs(),
        cfg.whitelist.len()
    );
    println!("config: {}", Config::path()?.display());
    if !elevation::is_elevated() {
        println!("not elevated: only your own processes are visible (run from an admin terminal to see all)");
    }

    let args: Vec<String> = std::env::args().collect();
    let duration = args
        .iter()
        .position(|a| a == "--duration")
        .and_then(|i| args.get(i + 1)?.parse::<u64>().ok())
        .map(Duration::from_secs);
    let mut trace = if elevation::is_elevated() {
        match etw::WriteTrace::start(etw::Owner::Watch) {
            Ok(t) => {
                // SAFETY: registers a handler that lives as long as the program.
                unsafe {
                    let _ = windows::Win32::System::Console::SetConsoleCtrlHandler(Some(on_console_end), true);
                }
                Some(t)
            }
            Err(e) => {
                println!("SSD write tracing unavailable ({e:#}), counting writes to all drives");
                None
            }
        }
    } else {
        None
    };
    println!("counting: {}", if trace.is_some() { "writes to SSDs (event tracing)" } else { "all drives (process counters)" });

    let mut engine = Engine::new(cfg);
    let mut lost = 0;
    let start = Instant::now();

    loop {
        if duration.is_some_and(|d| start.elapsed() >= d) {
            return Ok(());
        }
        let result = match &trace {
            Some(t) => engine.tick_trace(t)?,
            None => engine.tick()?,
        };
        if let Some(n) = trace.as_ref().and_then(|t| t.lost()) {
            if n > lost {
                lost = n;
                println!("some writes were missed, totals may be too low");
            }
        }
        if trace.as_ref().is_some_and(|t| !t.running()) {
            println!("SSD write tracing was stopped (another --watch?), counting writes to all drives");
            trace = None;
        }

        // Compact status line every tick.
        let top: Vec<String> = result
            .apps
            .iter()
            .take(5)
            .map(|a| format!("{}({})", a.name, human_bytes(a.volume_bytes)))
            .collect();
        println!(
            "[{:>5}s] {} procs, {} writing apps, {} breaches{}",
            start.elapsed().as_secs(),
            result.total_processes,
            result.apps.len(),
            result.breaches.len(),
            if top.is_empty() {
                String::new()
            } else {
                format!(" | top: {}", top.join(", "))
            }
        );
        for b in &result.breaches {
            println!(
                "  *** BREACH: {} wrote {} in {} s",
                b.name,
                human_bytes(b.volume_bytes),
                result.window.as_secs()
            );
            alerts::log_breach(b, result.window);
        }

        std::thread::sleep(Duration::from_secs(engine.config().sample_secs()));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tray(args: &[&str]) -> bool {
        is_tray_mode(&args.iter().map(|a| a.to_string()).collect::<Vec<_>>())
    }

    #[test]
    fn chooses_the_mode() {
        assert!(tray(&[]));
        assert!(tray(&["--config", "x.toml"]));
        assert!(tray(&[elevation::FROM_TASK]));
        assert!(!tray(&["--watch"]));
        assert!(!tray(&["--duration", "30"]));
    }
}
