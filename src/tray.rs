//! Tray mode: icon, menu and main window on the UI thread, sampling on a
//! worker thread.
//!
//! The worker runs the engine, raises toasts for breaches, reloads the config
//! when the file changes and sends a `Snapshot` after every tick. The UI thread
//! pumps Win32 messages (for the tray icon and the window), handles menu
//! clicks and passes each snapshot to the icon, tooltip and window.

use crate::alerts::{self, human_bytes, window_text};
use crate::config::Config;
use crate::etw::{Owner, WriteTrace};
use crate::engine::Engine;
use crate::gui::{Gui, GuiEvent, Snapshot};
use crate::{elevation, icon};
use anyhow::{Context, Result};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime};
use tray_icon::menu::{CheckMenuItem, Menu, MenuEvent, MenuItem, PredefinedMenuItem};
use tray_icon::{Icon, MouseButton, MouseButtonState, TrayIcon, TrayIconBuilder, TrayIconEvent};
use windows::Win32::Foundation::WAIT_OBJECT_0;
use windows::Win32::System::Threading::{GetCurrentProcess, SetPriorityClass, NORMAL_PRIORITY_CLASS};
use windows::Win32::UI::HiDpi::{GetDpiForSystem, GetSystemMetricsForDpi};
use windows::Win32::UI::WindowsAndMessaging::{
    DispatchMessageW, MsgWaitForMultipleObjects, PeekMessageW, TranslateMessage, MSG, PM_REMOVE,
    QS_ALLINPUT, SM_CXSMICON, WM_QUIT,
};

/// Wait this long before starting the write trace again after it failed.
const TRACE_RETRY: Duration = Duration::from_secs(60);

/// Run the tray app. `show_window`: open the main window right away
/// (interactive start) instead of only the tray icon (logon task).
pub fn run(cfg: Config, show_window: bool) -> Result<()> {
    // Task Scheduler starts programs below normal priority. On a busy CPU the
    // trace would then be read too late, and Windows drops unread events.
    // SAFETY: pseudo-handle of the current process.
    unsafe {
        let _ = SetPriorityClass(GetCurrentProcess(), NORMAL_PRIORITY_CLASS);
    }
    if let Some(e) = alerts::init_sender(&cfg) {
        alerts::show(
            "SsdWriteMon: notifications sent as Windows PowerShell",
            &format!("Could not create the Start-menu shortcut: {e}"),
        );
    }
    let paused = Arc::new(AtomicBool::new(false));
    let (tx, rx) = mpsc::channel();
    {
        let paused = paused.clone();
        let cfg = cfg.clone();
        std::thread::Builder::new()
            .name("sampler".into())
            .spawn(move || worker(cfg, paused, tx))
            .context("starting sampler thread")?;
    }
    crate::gui::enable_visual_styles();
    let ui = Ui::new(paused)?;
    if show_window {
        ui.gui.show();
    }
    let result = ui.run(rx);
    // The sampler thread dies with the process without dropping its trace.
    crate::etw::stop_own_session(Owner::Tray);
    result
}

// ---------------------------------------------------------------- worker ---

fn worker(cfg: Config, paused: Arc<AtomicBool>, tx: Sender<Snapshot>) {
    let path = Config::path().ok();
    let mut mtime = path.as_deref().and_then(modified);
    let mut engine = Engine::new(cfg);
    let mut config_error: Option<String> = None;
    // The write trace (SSD writes). If it can't start, the process write
    // counters stand in (all drives), and it is tried again each minute.
    let mut trace: Option<WriteTrace> = None;
    let mut trace_error: Option<String> = None;
    let mut trace_started = Instant::now();
    let mut next_try = Instant::now();
    // Loss counter of the running trace, and when writes were last missed.
    let mut lost = 0;
    let mut missed: Option<Instant> = None;

    loop {
        // Pick up edits to the config file (settings page or Notepad).
        if let Some(path) = &path {
            let now_mtime = modified(path);
            if now_mtime != mtime {
                mtime = now_mtime;
                match Config::load() {
                    Ok(new_cfg) => {
                        if new_cfg.alert.sender != engine.config().alert.sender {
                            if let Some(e) = alerts::init_sender(&new_cfg) {
                                alerts::show("SsdWriteMon: notifications sent as Windows PowerShell", &e);
                            }
                        }
                        engine.update_config(new_cfg);
                        config_error = None;
                    }
                    Err(e) => {
                        let msg = format!("{e:#}");
                        alerts::show("SsdWriteMon: settings not applied", &msg);
                        config_error = Some(format!("settings not applied: {msg}"));
                    }
                }
            }
        }

        let cfg = engine.config().clone();
        if trace.is_none() && Instant::now() >= next_try {
            match WriteTrace::start(Owner::Tray) {
                Ok(t) => {
                    trace = Some(t);
                    trace_error = None;
                    trace_started = Instant::now();
                    lost = 0;
                }
                Err(e) => {
                    trace_error = Some(format!("SSD write tracing unavailable ({e:#}), counting writes to all drives"));
                    next_try = Instant::now() + TRACE_RETRY;
                }
            }
        }
        let scope = if trace.is_some() { "SSD" } else { "all drives" };
        // While paused the engine raises no alerts and starts no cooldowns.
        engine.set_paused(paused.load(Ordering::Relaxed));
        let result = match &trace {
            Some(t) => engine.tick_trace(t),
            None => engine.tick(),
        };

        if let Some(n) = trace.as_ref().and_then(|t| t.lost()) {
            if n > lost {
                lost = n;
                missed = Some(Instant::now());
            }
        }
        if trace.as_ref().is_some_and(|t| !t.running()) {
            // Stopped from outside: start it again on the next round, or, if
            // that happens over and over, after a while.
            trace = None;
            trace_error = Some("SSD write tracing was stopped, counting writes to all drives".into());
            missed = Some(Instant::now());
            next_try = Instant::now();
            if trace_started.elapsed() < TRACE_RETRY {
                next_try += TRACE_RETRY;
            }
        }
        // Missed writes matter as long as they'd be inside the window.
        let window = Duration::from_secs(cfg.interval_secs());
        let missed_text = missed
            .filter(|t| t.elapsed() < window)
            .map(|_| "some writes were missed, totals may be too low".to_string());
        let error = config_error.clone().or_else(|| trace_error.clone()).or(missed_text);
        let snapshot = match result {
            Ok(r) => {
                for app in &r.breaches {
                    alerts::notify_breach(app, &cfg, r.window);
                    alerts::log_breach(app, r.window);
                }
                Snapshot {
                    apps: r.apps,
                    window: r.window,
                    limit_bytes: cfg.threshold_bytes(),
                    limit_text: limit_text(&cfg),
                    alerts_enabled: cfg.alert.enabled,
                    total_bps: r.total_bps,
                    sample_secs: cfg.sample_secs(),
                    new_alerts: r.breaches.len(),
                    error,
                    scope,
                }
            }
            Err(e) => Snapshot {
                apps: Vec::new(),
                window: Duration::ZERO,
                limit_bytes: cfg.threshold_bytes(),
                limit_text: limit_text(&cfg),
                alerts_enabled: cfg.alert.enabled,
                total_bps: 0.0,
                sample_secs: cfg.sample_secs(),
                new_alerts: 0,
                error: Some(format!("sampling failed: {e:#}")),
                scope,
            },
        };
        if tx.send(snapshot).is_err() {
            return; // UI is gone.
        }
        std::thread::sleep(Duration::from_secs(cfg.sample_secs()));
    }
}

fn modified(path: &Path) -> Option<SystemTime> {
    std::fs::metadata(path).and_then(|m| m.modified()).ok()
}

fn limit_text(cfg: &Config) -> String {
    let gib = format!("{:.2}", cfg.alert.amount_gib);
    let gib = gib.trim_end_matches('0').trim_end_matches('.');
    format!("limit {gib} GiB per {} min", cfg.alert.interval_minutes)
}

// -------------------------------------------------------------------- UI ---

#[derive(Clone, Copy, PartialEq)]
enum Look {
    Normal,
    Paused,
    Alert,
}

struct Ui {
    tray: TrayIcon,
    gui: Gui,
    open: MenuItem,
    pause: CheckMenuItem,
    autostart: CheckMenuItem,
    exit: MenuItem,
    paused: Arc<AtomicBool>,
    /// Set by the installer when it is about to replace the exe.
    quit_signal: Option<crate::system::ExitSignal>,
    look: Look,
    over: bool,
}

impl Ui {
    fn new(paused: Arc<AtomicBool>) -> Result<Self> {
        let menu = Menu::new();
        let open = MenuItem::new("Open SSD Write Monitor", true, None);
        let pause = CheckMenuItem::new("Pause alerts", true, false, None);
        let autostart = CheckMenuItem::new("Start with Windows", true, elevation::task_exists(), None);
        let exit = MenuItem::new("Exit", true, None);
        menu.append_items(&[
            &open,
            &PredefinedMenuItem::separator(),
            &pause,
            &autostart,
            &PredefinedMenuItem::separator(),
            &exit,
        ])?;

        let tray = TrayIconBuilder::new()
            .with_menu(Box::new(menu))
            .with_menu_on_left_click(false)
            .with_tooltip("SSD Write Monitor")
            .with_icon(make_icon(Look::Normal))
            .build()
            .context("creating tray icon")?;

        Ok(Self {
            tray,
            gui: Gui::new()?,
            open,
            pause,
            autostart,
            exit,
            paused,
            quit_signal: crate::system::ExitSignal::open(),
            look: Look::Normal,
            over: false,
        })
    }

    fn run(mut self, rx: Receiver<Snapshot>) -> Result<()> {
        let mut msg = MSG::default();
        loop {
            // Sleep until a window message arrives or 250 ms pass.
            // SAFETY: standard Win32 message pump on the thread owning the
            // tray and main windows.
            unsafe {
                // Also wake for the installer's request to quit.
                let wait = match &self.quit_signal {
                    Some(signal) => {
                        MsgWaitForMultipleObjects(Some(&[signal.handle()]), false, 250, QS_ALLINPUT)
                    }
                    None => MsgWaitForMultipleObjects(None, false, 250, QS_ALLINPUT),
                };
                if self.quit_signal.is_some() && wait == WAIT_OBJECT_0 {
                    return Ok(());
                }
                while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                    if msg.message == WM_QUIT {
                        return Ok(());
                    }
                    if self.gui.translate(&msg) {
                        continue;
                    }
                    let _ = TranslateMessage(&msg);
                    DispatchMessageW(&msg);
                }
            }

            // Left click (or double click) on the icon opens the window.
            while let Ok(event) = TrayIconEvent::receiver().try_recv() {
                match event {
                    TrayIconEvent::Click {
                        button: MouseButton::Left,
                        button_state: MouseButtonState::Up,
                        ..
                    }
                    | TrayIconEvent::DoubleClick { button: MouseButton::Left, .. } => self.gui.show(),
                    _ => {}
                }
            }

            while let Ok(event) = MenuEvent::receiver().try_recv() {
                if event.id == *self.exit.id() {
                    return Ok(());
                }
                self.on_menu(&event);
            }

            for event in self.gui.take_events() {
                match event {
                    GuiEvent::AutostartChanged => self.autostart.set_checked(elevation::task_exists()),
                }
            }

            if let Some(snapshot) = rx.try_iter().last() {
                self.show(&snapshot);
            }
        }
    }

    fn on_menu(&mut self, event: &MenuEvent) {
        if event.id == *self.open.id() {
            self.gui.show();
        } else if event.id == *self.pause.id() {
            let paused = self.pause.is_checked();
            self.paused.store(paused, Ordering::Relaxed);
            self.gui.set_paused(paused);
            self.refresh_look();
        } else if event.id == *self.autostart.id() {
            // The app runs elevated, so the task can be changed directly.
            let result = if self.autostart.is_checked() {
                elevation::create_task()
            } else {
                elevation::delete_task()
            };
            if let Err(e) = result {
                alerts::show("SsdWriteMon: startup not changed", &format!("{e:#}"));
            }
            // The click already toggled the check; show the real state.
            let on = elevation::task_exists();
            self.autostart.set_checked(on);
            self.gui.set_autostart(on);
        }
    }

    fn show(&mut self, snap: &Snapshot) {
        self.gui.update(snap);

        let over: Vec<&str> = snap.apps.iter().filter(|a| a.exceeded).map(|a| a.name.as_str()).collect();
        let tooltip = match (over.first(), snap.apps.first()) {
            (Some(name), _) => format!("SSD Write Monitor\nOver limit: {name}"),
            (None, Some(app)) => format!(
                "SSD Write Monitor\nTop: {} {} in {}",
                app.name,
                human_bytes(app.volume_bytes),
                window_text(snap.window)
            ),
            (None, None) => "SSD Write Monitor".to_string(),
        };
        let _ = self.tray.set_tooltip(Some(truncate(&tooltip, 120)));
        self.over = !over.is_empty();
        self.refresh_look();
    }

    fn refresh_look(&mut self) {
        let look = if self.paused.load(Ordering::Relaxed) {
            Look::Paused
        } else if self.over {
            Look::Alert
        } else {
            Look::Normal
        };
        if look != self.look {
            self.look = look;
            let _ = self.tray.set_icon(Some(make_icon(look)));
        }
    }
}

fn truncate(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        s.to_string()
    } else {
        let mut t: String = s.chars().take(max - 1).collect();
        t.push('…');
        t
    }
}

fn make_icon(look: Look) -> Icon {
    let state = match look {
        Look::Normal => icon::State::Normal,
        Look::Paused => icon::State::Paused,
        Look::Alert => icon::State::Alert,
    };
    // Render at the size the notification area shows (16 px at 100 %
    // scaling, 24 at 150 %, ...) rather than letting Windows shrink it.
    // SAFETY: plain metric queries.
    let size = unsafe {
        GetSystemMetricsForDpi(SM_CXSMICON, GetDpiForSystem()).clamp(16, 64) as u32
    };
    Icon::from_rgba(icon::rgba(state, size), size, size).expect("valid icon size")
}
