//! The main window: a Resource Monitor-style view with three tabs.
//!
//! - Activity: total write-rate graph and a sortable table of every app that
//!   wrote inside the measurement window.
//! - Alerts: the alert history from `alerts.log`.
//! - Settings: everything in `config.toml`, plus "Start with Windows".
//!
//! Plain Win32 controls (Common Controls 6, per-monitor DPI aware). The window
//! lives on the tray thread and is pumped by its message loop; closing it only
//! hides it. Window procedures reach the shared state through a pointer in
//! GWLP_USERDATA; state is split into small Cell/RefCell pieces and no borrow
//! is held across a SendMessage, because controls call back synchronously.

mod activity;
mod details;
mod graph;
mod history;
mod settings;
mod util;

use crate::engine::AppStat;
use anyhow::{bail, Context, Result};
use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::time::{Duration, Instant};
use util::{scale, send};
use windows::core::{w, HSTRING, PCWSTR};
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows::Win32::Graphics::Gdi::{
    CreateCompatibleBitmap, CreateCompatibleDC, CreateFontIndirectW, CreateSolidBrush, DeleteDC,
    DeleteObject, FillRect, GetDC, GetMonitorInfoW, GetPixel, GetSysColor, GetSysColorBrush,
    MonitorFromPoint, RedrawWindow, ReleaseDC, SelectObject, SetBkMode, COLOR_BTNFACE, HBRUSH,
    HDC, HFONT, MONITORINFO, MONITOR_DEFAULTTOPRIMARY, RDW_ALLCHILDREN, RDW_ERASE, RDW_INVALIDATE,
    TRANSPARENT,
};
use windows::Win32::Foundation::COLORREF;
use windows::Win32::System::ApplicationInstallationAndServicing::{
    ActivateActCtx, CreateActCtxW, ACTCTXW,
};

const ACTCTX_FLAG_RESOURCE_NAME_VALID: u32 = 0x08;
const ACTCTX_FLAG_HMODULE_VALID: u32 = 0x80;
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Controls::{
    CloseThemeData, DrawThemeBackground, OpenThemeData, NMHDR, TABP_BODY, TCIF_TEXT, TCITEMW,
    TCM_ADJUSTRECT, TCM_INSERTITEMW, TCN_SELCHANGE, WC_TABCONTROLW,
};
use windows::Win32::UI::HiDpi::{GetDpiForSystem, GetDpiForWindow, GetSystemMetricsForDpi, SystemParametersInfoForDpi};
use windows::Win32::UI::WindowsAndMessaging::*;

const CLASS: PCWSTR = w!("SsdWriteMon.Main");
/// Window title, with the version so that users can tell what they run.
const TITLE: &str = concat!("SSD Write Monitor ", env!("CARGO_PKG_VERSION"));
/// Plain white panel covering the tab's page area, under the page controls,
/// so labels and check boxes sit on one uniform background.
const BACKDROP_CLASS: PCWSTR = w!("SsdWriteMon.Backdrop");

/// Control ids (WM_COMMAND / WM_NOTIFY).
mod ids {
    pub const TAB: u16 = 100;
}

/// What the worker measured in one tick.
pub struct Snapshot {
    pub apps: Vec<AppStat>,
    pub window: Duration,
    pub limit_bytes: u64,
    pub limit_text: String,
    pub alerts_enabled: bool,
    pub total_bps: f64,
    pub sample_secs: u64,
    pub new_alerts: usize,
    pub error: Option<String>,
    /// What the totals cover: "SSD" or "all drives".
    pub scope: &'static str,
}

/// Things the window changed that the tray menu must reflect.
pub enum GuiEvent {
    AutostartChanged,
}

#[derive(Clone, Copy, Default)]
struct Controls {
    tab: HWND,
    backdrop: HWND,
    act: activity::Controls,
    hist: history::Controls,
    set: settings::Controls,
}

/// State shared by the window procedures and the public API.
struct Inner {
    hwnd: Cell<HWND>,
    created: Cell<bool>,
    /// Tab page background, the colour the visual style gives tab panes.
    pane_brush: Cell<HBRUSH>,
    /// Placed on screen yet (centred on the primary display at first show;
    /// after that it stays where the user puts it).
    placed: Cell<bool>,
    dpi: Cell<u32>,
    font: Cell<HFONT>,
    tab: Cell<usize>,
    c: Cell<Controls>,
    /// The Details window, once it has been opened.
    details: Cell<HWND>,
    paused: Cell<bool>,
    events: RefCell<Vec<GuiEvent>>,
    activity: activity::State,
    history: history::State,
    settings: settings::State,
}

pub struct Gui {
    inner: Rc<Inner>,
}

/// Message another instance posts to bring the window up.
fn show_message() -> u32 {
    // SAFETY: plain registration of a string message id.
    unsafe { RegisterWindowMessageW(w!("SsdWriteMon.ShowWindow")) }
}

/// Ask a running instance (possibly elevated) to show its window.
pub fn signal_show() -> bool {
    // SAFETY: lookup by our class name and a posted message, no pointers.
    unsafe {
        match FindWindowW(CLASS, PCWSTR::null()) {
            Ok(hwnd) if !hwnd.is_invalid() => {
                PostMessageW(Some(hwnd), show_message(), WPARAM(0), LPARAM(0)).is_ok()
            }
            _ => false,
        }
    }
}

/// Wait up to `timeout` for an instance to start, then ask it to show.
pub fn wait_and_signal_show(timeout: Duration) {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if signal_show() {
            return;
        }
        std::thread::sleep(Duration::from_millis(200));
    }
}

/// Activate Common Controls 6 for this thread, from the manifest embedded
/// as resource 2 (see build.rs). Call before creating any window.
pub fn enable_visual_styles() {
    // SAFETY: the context is activated for the thread's lifetime and never
    // released; strings outlive the calls.
    unsafe {
        let Ok(module) = GetModuleHandleW(PCWSTR::null()) else { return };
        let exe = std::env::current_exe().unwrap_or_default();
        let exe = HSTRING::from(exe.as_os_str());
        let ctx = ACTCTXW {
            cbSize: std::mem::size_of::<ACTCTXW>() as u32,
            dwFlags: ACTCTX_FLAG_RESOURCE_NAME_VALID | ACTCTX_FLAG_HMODULE_VALID,
            lpSource: PCWSTR(exe.as_ptr()),
            lpResourceName: PCWSTR(2 as _),
            hModule: module,
            ..Default::default()
        };
        if let Ok(handle) = CreateActCtxW(&ctx) {
            let mut cookie = 0usize;
            let _ = ActivateActCtx(Some(handle), &mut cookie);
        }
    }
}

fn message_font(dpi: u32) -> HFONT {
    // SAFETY: NONCLIENTMETRICSW is filled by the system; the font is ours.
    unsafe {
        let mut ncm = NONCLIENTMETRICSW {
            cbSize: std::mem::size_of::<NONCLIENTMETRICSW>() as u32,
            ..Default::default()
        };
        let _ = SystemParametersInfoForDpi(
            SPI_GETNONCLIENTMETRICS.0,
            ncm.cbSize,
            Some(&mut ncm as *mut _ as *mut _),
            0,
            dpi,
        );
        CreateFontIndirectW(&ncm.lfMessageFont)
    }
}

impl Gui {
    /// Create the (hidden) window and its controls.
    pub fn new() -> Result<Self> {
        // SAFETY: standard window-class registration and creation; the Inner
        // pointer stored in GWLP_USERDATA stays valid while `Gui` lives
        // (Drop destroys the window first).
        unsafe {
            let hinst = GetModuleHandleW(PCWSTR::null()).context("GetModuleHandleW")?;
            let dpi = GetDpiForSystem();
            let icon = |metric, dpi| {
                let size = GetSystemMetricsForDpi(metric, dpi);
                LoadImageW(Some(hinst.into()), PCWSTR(1 as _), IMAGE_ICON, size, size, LR_DEFAULTCOLOR)
                    .map(|h| HICON(h.0))
                    .unwrap_or_default()
            };
            let class = WNDCLASSEXW {
                cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
                style: CS_HREDRAW | CS_VREDRAW,
                lpfnWndProc: Some(wndproc),
                hInstance: hinst.into(),
                hIcon: icon(SM_CXICON, dpi),
                hIconSm: icon(SM_CXSMICON, dpi),
                hCursor: LoadCursorW(None, IDC_ARROW).unwrap_or_default(),
                // The face colour around the tab control, as in dialogs.
                hbrBackground: GetSysColorBrush(COLOR_BTNFACE),
                lpszClassName: CLASS,
                ..Default::default()
            };
            if RegisterClassExW(&class) == 0 {
                bail!("RegisterClassExW failed");
            }
            graph::register(hinst.into())?;
            let backdrop_class = WNDCLASSEXW {
                cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
                lpfnWndProc: Some(backdrop_proc),
                hInstance: hinst.into(),
                hCursor: class.hCursor,
                // Painted on WM_ERASEBKGND with the tab pane's colour.
                lpszClassName: BACKDROP_CLASS,
                ..Default::default()
            };
            if RegisterClassExW(&backdrop_class) == 0 {
                bail!("RegisterClassExW (backdrop) failed");
            }

            let inner = Rc::new(Inner {
                hwnd: Cell::new(HWND::default()),
                created: Cell::new(false),
                pane_brush: Cell::new(pane_brush()),
                placed: Cell::new(false),
                dpi: Cell::new(dpi),
                font: Cell::new(HFONT::default()),
                tab: Cell::new(0),
                c: Cell::new(Controls::default()),
                details: Cell::new(HWND::default()),
                paused: Cell::new(false),
                events: RefCell::new(Vec::new()),
                activity: activity::State::default(),
                history: history::State::default(),
                settings: settings::State::default(),
            });

            let hwnd = CreateWindowExW(
                WS_EX_CONTROLPARENT,
                CLASS,
                &HSTRING::from(TITLE),
                WS_OVERLAPPEDWINDOW | WS_CLIPCHILDREN,
                CW_USEDEFAULT,
                CW_USEDEFAULT,
                scale(940, dpi),
                scale(620, dpi),
                None,
                None,
                Some(hinst.into()),
                Some(Rc::as_ptr(&inner) as *const _),
            )
            .context("creating the main window")?;
            inner.hwnd.set(hwnd);
            let dpi = GetDpiForWindow(hwnd).max(96);
            inner.dpi.set(dpi);
            inner.font.set(message_font(dpi));

            // Allow the "show" request from a non-elevated launcher.
            let _ = ChangeWindowMessageFilterEx(hwnd, show_message(), MSGFLT_ALLOW, None);

            // Tab control first, then the pages' controls on top of it.
            let tab = util::child(hwnd, WC_TABCONTROLW, "", (WS_TABSTOP | WS_CLIPSIBLINGS).0, 0, ids::TAB);
            for (i, title) in ["Activity", "Alerts", "Settings"].iter().enumerate() {
                let mut text = util::wide(title);
                let item = TCITEMW {
                    mask: TCIF_TEXT,
                    pszText: windows::core::PWSTR(text.as_mut_ptr()),
                    ..Default::default()
                };
                send(tab, TCM_INSERTITEMW, i, &item as *const _ as isize);
            }
            let backdrop = util::child(hwnd, BACKDROP_CLASS, "", WS_CLIPSIBLINGS.0, 0, 101);
            let c = Controls {
                tab,
                backdrop,
                act: activity::Controls::create(hwnd, Rc::as_ptr(&inner) as isize, dpi),
                hist: history::Controls::create(hwnd, dpi),
                set: settings::Controls::create(hwnd),
            };
            // Z-order from the bottom: tab control, backdrop, page controls.
            for h in [backdrop, tab] {
                let _ = SetWindowPos(h, Some(HWND_BOTTOM), 0, 0, 0, 0, SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE);
            }
            inner.c.set(c);
            inner.created.set(true);
            inner.apply_font();
            inner.select_tab(0);
            inner.layout();
            settings::load(&inner);
            Ok(Self { inner })
        }
    }

    /// Show, restore and focus the window.
    pub fn show(&self) {
        self.inner.show();
    }

    /// Feed one worker snapshot.
    pub fn update(&self, snap: &Snapshot) {
        activity::update(&self.inner, snap);
        if snap.new_alerts > 0 {
            history::reload(&self.inner);
        }
    }

    pub fn set_paused(&self, paused: bool) {
        self.inner.paused.set(paused);
        activity::refresh_summary(&self.inner);
    }

    /// The tray menu changed "Start with Windows".
    pub fn set_autostart(&self, on: bool) {
        settings::sync_autostart(&self.inner, on);
    }

    pub fn take_events(&self) -> Vec<GuiEvent> {
        std::mem::take(&mut self.inner.events.borrow_mut())
    }

    /// Keyboard navigation (Tab, Enter) between the window's controls.
    /// Returns true if the message was consumed.
    pub fn translate(&self, msg: &MSG) -> bool {
        if details::translate(&self.inner, msg) {
            return true;
        }
        let hwnd = self.inner.hwnd.get();
        // SAFETY: plain dialog-manager call on our own window.
        unsafe { IsWindowVisible(hwnd).as_bool() && IsDialogMessageW(hwnd, msg).as_bool() }
    }
}

impl Drop for Gui {
    fn drop(&mut self) {
        // SAFETY: detach the state pointer before the window goes away.
        unsafe {
            let hwnd = self.inner.hwnd.get();
            SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
            let _ = DestroyWindow(hwnd);
        }
    }
}

impl Inner {
    fn visible(&self) -> bool {
        // SAFETY: query on our own window.
        unsafe { IsWindowVisible(self.hwnd.get()).as_bool() }
    }

    fn show(&self) {
        let hwnd = self.hwnd.get();
        if !self.placed.replace(true) {
            self.center_on_primary();
        }
        // SAFETY: plain window-state calls on our own window.
        unsafe {
            if IsIconic(hwnd).as_bool() {
                let _ = ShowWindow(hwnd, SW_RESTORE);
            } else {
                let _ = ShowWindow(hwnd, SW_SHOW);
                // The first ShowWindow of a process may be replaced by the
                // show state its launcher asked for (e.g. hidden); repeat.
                if !IsWindowVisible(hwnd).as_bool() {
                    let _ = ShowWindow(hwnd, SW_SHOW);
                }
            }
            let _ = SetForegroundWindow(hwnd);
        }
        self.refresh_page();
    }

    /// Bring the visible page up to date (pages skip work while hidden).
    fn refresh_page(&self) {
        match self.tab.get() {
            0 => activity::refresh(self),
            1 => history::reload(self),
            _ => {
                if !self.settings.dirty.get() {
                    settings::load(self);
                }
            }
        }
    }

    fn select_tab(&self, index: usize) {
        self.tab.set(index);
        let c = self.c.get();
        c.act.show(index == 0);
        c.hist.show(index == 1);
        c.set.show(index == 2);
        self.refresh_page();
    }

    fn apply_font(&self) {
        let c = self.c.get();
        let font = self.font.get();
        util::set_font(c.tab, font);
        c.act.set_font(font);
        c.hist.set_font(font);
        c.set.set_font(font);
    }

    fn layout(&self) {
        if !self.created.get() {
            return;
        }
        let hwnd = self.hwnd.get();
        let dpi = self.dpi.get();
        let c = self.c.get();
        let mut rc = RECT::default();
        // SAFETY: plain geometry calls on our own windows.
        unsafe {
            let _ = GetClientRect(hwnd, &mut rc);
            let m = scale(8, dpi);
            let _ = MoveWindow(c.tab, m, m, rc.right - 2 * m, rc.bottom - 2 * m, true);
        }
        let m = scale(8, dpi);
        let mut page = RECT { left: m, top: m, right: rc.right - m, bottom: rc.bottom - m };
        send(c.tab, TCM_ADJUSTRECT, 0, &mut page as *mut _ as isize);
        // SAFETY: plain geometry call on our own child window.
        unsafe {
            let _ = MoveWindow(c.backdrop, page.left, page.top, page.right - page.left, page.bottom - page.top, true);
        }
        let pad = scale(6, dpi);
        let page = RECT {
            left: page.left + pad,
            top: page.top + pad,
            right: page.right - pad,
            bottom: page.bottom - pad,
        };
        c.act.layout(page, dpi);
        c.hist.layout(page, dpi);
        c.set.layout(page, dpi, self.font.get());
    }

    /// Default size, centred in the primary display's work area (the
    /// screen without the taskbar), at that display's scaling.
    fn center_on_primary(&self) {
        let hwnd = self.hwnd.get();
        // SAFETY: monitor queries and geometry calls on our own window.
        unsafe {
            let monitor = MonitorFromPoint(POINT { x: 0, y: 0 }, MONITOR_DEFAULTTOPRIMARY);
            let mut mi = MONITORINFO { cbSize: std::mem::size_of::<MONITORINFO>() as u32, ..Default::default() };
            if !GetMonitorInfoW(monitor, &mut mi).as_bool() {
                return;
            }
            let work = mi.rcWork;
            // Twice: moving onto a display with other scaling changes the
            // window's DPI (and, through WM_DPICHANGED, its size and place).
            for _ in 0..2 {
                let dpi = GetDpiForWindow(hwnd).max(96);
                let w = scale(940, dpi).min(work.right - work.left);
                let h = scale(620, dpi).min(work.bottom - work.top);
                let x = work.left + (work.right - work.left - w) / 2;
                let y = work.top + (work.bottom - work.top - h) / 2;
                let _ = SetWindowPos(hwnd, None, x, y, w, h, SWP_NOZORDER | SWP_NOACTIVATE);
            }
        }
    }

    fn on_dpi_changed(&self, dpi: u32, suggested: &RECT) {
        let old = self.dpi.replace(dpi);
        let old_font = self.font.replace(message_font(dpi));
        self.apply_font();
        // SAFETY: the old font is no longer selected into any control.
        unsafe {
            let _ = DeleteObject(old_font.into());
        }
        let c = self.c.get();
        c.act.rescale_columns(old, dpi);
        c.hist.rescale_columns(old, dpi);
        // SAFETY: resize to the rectangle Windows suggests for the new DPI.
        unsafe {
            let _ = SetWindowPos(
                self.hwnd.get(),
                None,
                suggested.left,
                suggested.top,
                suggested.right - suggested.left,
                suggested.bottom - suggested.top,
                SWP_NOZORDER | SWP_NOACTIVATE,
            );
        }
        self.layout();
    }

    fn handle(&self, hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> Option<LRESULT> {
        match msg {
            WM_SIZE => {
                self.layout();
                Some(LRESULT(0))
            }
            WM_GETMINMAXINFO => {
                let dpi = self.dpi.get();
                // SAFETY: lParam points to a MINMAXINFO for this message.
                let mmi = unsafe { &mut *(lp.0 as *mut MINMAXINFO) };
                mmi.ptMinTrackSize.x = scale(720, dpi);
                mmi.ptMinTrackSize.y = scale(520, dpi);
                Some(LRESULT(0))
            }
            WM_DPICHANGED => {
                // SAFETY: lParam points to the suggested RECT for this message.
                let rect = unsafe { *(lp.0 as *const RECT) };
                self.on_dpi_changed((wp.0 & 0xffff) as u32, &rect);
                Some(LRESULT(0))
            }
            // Sign-out, or an installer closing the app through Restart
            // Manager to replace its files: agree, then quit cleanly so the
            // tray icon is removed.
            WM_QUERYENDSESSION => Some(LRESULT(1)),
            WM_ENDSESSION => {
                if wp.0 != 0 {
                    // SAFETY: posts WM_QUIT to this (the UI) thread.
                    unsafe { PostQuitMessage(0) };
                }
                Some(LRESULT(0))
            }
            WM_CLOSE => {
                // Closing only hides the window; the monitor keeps running.
                // SAFETY: plain call on our own window.
                unsafe {
                    let _ = ShowWindow(hwnd, SW_HIDE);
                }
                Some(LRESULT(0))
            }
            WM_CTLCOLORSTATIC | WM_CTLCOLORBTN => {
                // Labels and check boxes on the tab page background.
                // SAFETY: wParam is the control's HDC for these messages.
                unsafe {
                    SetBkMode(HDC(wp.0 as *mut _), TRANSPARENT);
                    Some(LRESULT(self.pane_brush.get().0 as isize))
                }
            }
            WM_THEMECHANGED | WM_SYSCOLORCHANGE => {
                let old = self.pane_brush.replace(pane_brush());
                // SAFETY: the old brush is no longer handed out; repaint all.
                unsafe {
                    let _ = DeleteObject(old.into());
                    let _ = RedrawWindow(Some(hwnd), None, None, RDW_INVALIDATE | RDW_ERASE | RDW_ALLCHILDREN);
                }
                None
            }
            WM_NOTIFY => {
                // SAFETY: lParam points to an NMHDR (or a larger struct
                // starting with one) for WM_NOTIFY.
                let hdr = unsafe { &*(lp.0 as *const NMHDR) };
                let c = self.c.get();
                if hdr.hwndFrom == c.tab && hdr.code == TCN_SELCHANGE {
                    let i = send(c.tab, windows::Win32::UI::Controls::TCM_GETCURSEL, 0, 0);
                    self.select_tab(i.max(0) as usize);
                    return Some(LRESULT(0));
                }
                if hdr.hwndFrom == c.act.list {
                    return activity::notify(self, lp);
                }
                None
            }
            WM_COMMAND => {
                let id = (wp.0 & 0xffff) as u16;
                let code = ((wp.0 >> 16) & 0xffff) as u32;
                if history::command(self, id) || settings::command(self, id, code) {
                    return Some(LRESULT(0));
                }
                None
            }
            WM_CONTEXTMENU => {
                if HWND(wp.0 as *mut _) == self.c.get().act.list {
                    let x = (lp.0 & 0xffff) as i16 as i32;
                    let y = ((lp.0 >> 16) & 0xffff) as i16 as i32;
                    activity::context_menu(self, x, y);
                    return Some(LRESULT(0));
                }
                None
            }
            m if m == show_message() => {
                self.show();
                Some(LRESULT(0))
            }
            _ => None,
        }
    }
}

extern "system" fn backdrop_proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    // SAFETY: wParam is the HDC for WM_ERASEBKGND; the parent's Inner is
    // valid while the backdrop (its child) exists.
    unsafe {
        if msg == WM_ERASEBKGND {
            if let Some(inner) = GetParent(hwnd).ok().and_then(|p| inner_of(p)) {
                let mut rc = RECT::default();
                let _ = GetClientRect(hwnd, &mut rc);
                FillRect(HDC(wp.0 as *mut _), &rc, inner.pane_brush.get());
                return LRESULT(1);
            }
        }
        DefWindowProcW(hwnd, msg, wp, lp)
    }
}

/// Brush of the colour the visual style paints tab panes with (sampled
/// from the themed tab body), or the dialog face colour without a theme
/// (classic and high-contrast modes).
fn pane_brush() -> HBRUSH {
    // SAFETY: a theme handle and a small memory bitmap, all released here.
    unsafe {
        let mut color = COLORREF(GetSysColor(COLOR_BTNFACE));
        let theme = OpenThemeData(None, w!("TAB"));
        if !theme.is_invalid() {
            let screen = GetDC(None);
            let dc = CreateCompatibleDC(Some(screen));
            let bmp = CreateCompatibleBitmap(screen, 16, 16);
            let old = SelectObject(dc, bmp.into());
            let rc = RECT { left: 0, top: 0, right: 16, bottom: 16 };
            if DrawThemeBackground(theme, dc, TABP_BODY.0, 0, &rc, None).is_ok() {
                let c = GetPixel(dc, 8, 8);
                if c.0 != u32::MAX {
                    color = c;
                }
            }
            SelectObject(dc, old);
            let _ = DeleteObject(bmp.into());
            let _ = DeleteDC(dc);
            ReleaseDC(None, screen);
            let _ = CloseThemeData(theme);
        }
        CreateSolidBrush(color)
    }
}

/// Recover the shared state from a window's GWLP_USERDATA.
///
/// # Safety
/// The pointer must have been stored by this module and still be alive.
unsafe fn inner_of<'a>(hwnd: HWND) -> Option<&'a Inner> {
    // SAFETY: see function contract.
    unsafe {
        let p = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *const Inner;
        p.as_ref()
    }
}

extern "system" fn wndproc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    // SAFETY: GWLP_USERDATA holds the Inner pointer passed at creation (set
    // here on WM_NCCREATE), valid until Gui::drop clears it.
    unsafe {
        if msg == WM_NCCREATE {
            let cs = &*(lp.0 as *const CREATESTRUCTW);
            SetWindowLongPtrW(hwnd, GWLP_USERDATA, cs.lpCreateParams as isize);
        }
        if let Some(inner) = inner_of(hwnd) {
            if let Some(result) = inner.handle(hwnd, msg, wp, lp) {
                return result;
            }
        }
        DefWindowProcW(hwnd, msg, wp, lp)
    }
}
