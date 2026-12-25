//! Activity tab: summary line, total write-rate graph and a sortable,
//! virtual (owner-data) list of every app that wrote inside the window.

use super::util::{self, rate_text, scale, send};
use super::{details, graph, Inner, Snapshot};
use crate::alerts::{human_bytes, window_text};
use crate::config::Config;
use crate::engine::WriterStat;
use std::cell::{Cell, RefCell};
use std::cmp::Ordering;
use std::collections::{HashSet, VecDeque};
use windows::core::HSTRING;
use windows::Win32::Foundation::{COLORREF, HWND, LPARAM, LRESULT, POINT, RECT};
use windows::Win32::Graphics::Gdi::{InvalidateRect, HFONT};
use windows::Win32::UI::Controls::*;
use windows::Win32::UI::WindowsAndMessaging::{
    AppendMenuW, CreatePopupMenu, DestroyMenu, GetCursorPos, MessageBoxW, MoveWindow, ShowWindow,
    TrackPopupMenu, MB_ICONERROR, MB_OK, MF_GRAYED, MF_SEPARATOR, MF_STRING, SW_HIDE,
    SW_SHOW, TPM_RETURNCMD, TPM_RIGHTBUTTON, WS_TABSTOP,
};

const ID_SUMMARY: u16 = 110;
const ID_GRAPH: u16 = 111;
const ID_LIST: u16 = 112;

/// Graph history length (points).
pub const GRAPH_POINTS: usize = 150;

#[derive(Clone, Copy, PartialEq)]
enum Col {
    Name,
    Starter,
    Procs,
    Written,
    Average,
    Now,
    Percent,
    Status,
}

const COLUMNS: [(Col, &str, i32, bool); 8] = [
    (Col::Name, "Application", 185, false),
    (Col::Starter, "Started by", 140, false),
    (Col::Procs, "Processes", 70, true),
    (Col::Written, "Written in window", 115, true),
    (Col::Average, "Average rate", 95, true),
    (Col::Now, "Current rate", 95, true),
    (Col::Percent, "% of limit", 75, true),
    (Col::Status, "Status", 70, false),
];
/// Index of the Written column, by which the list is sorted at first.
const WRITTEN: usize = 3;

struct Row {
    name: String,
    starter: String,
    procs: usize,
    written: u64,
    avg: f64,
    now: f64,
    percent: f64,
    over: bool,
    ignored: bool,
    writers: Vec<WriterStat>,
    more_writers: bool,
}

impl Row {
    fn cell(&self, col: Col) -> String {
        match col {
            Col::Name => self.name.clone(),
            Col::Starter => self.starter.clone(),
            Col::Procs => {
                if self.procs == 0 {
                    "exited".into()
                } else {
                    self.procs.to_string()
                }
            }
            Col::Written => human_bytes(self.written),
            Col::Average => rate_text(self.avg),
            Col::Now => rate_text(self.now),
            Col::Percent => format!("{:.1} %", self.percent),
            Col::Status => {
                if self.over {
                    "Over limit".into()
                } else if self.ignored {
                    "Ignored".into()
                } else {
                    String::new()
                }
            }
        }
    }

    fn cmp(&self, other: &Row, col: Col) -> Ordering {
        let by = match col {
            Col::Name => self.name.to_lowercase().cmp(&other.name.to_lowercase()),
            Col::Starter => self.starter.to_lowercase().cmp(&other.starter.to_lowercase()),
            Col::Procs => self.procs.cmp(&other.procs),
            Col::Written | Col::Percent => self.written.cmp(&other.written),
            Col::Average => self.avg.total_cmp(&other.avg),
            Col::Now => self.now.total_cmp(&other.now),
            Col::Status => (self.over, self.ignored).cmp(&(other.over, other.ignored)),
        };
        by.then_with(|| self.name.cmp(&other.name))
    }
}

#[derive(Default)]
pub struct Summary {
    total_bps: f64,
    window: std::time::Duration,
    limit_text: String,
    alerts_enabled: bool,
    error: Option<String>,
    apps: usize,
    pub sample_secs: u64,
    pub scope: &'static str,
}

pub struct State {
    rows: RefCell<Vec<Row>>,
    sort: Cell<(usize, bool)>, // (column, descending)
    selected: RefCell<Option<String>>,
    updating: Cell<bool>,
    pub points: RefCell<VecDeque<f64>>,
    pub summary: RefCell<Summary>,
}

impl Default for State {
    fn default() -> Self {
        Self {
            rows: RefCell::default(),
            sort: Cell::new((WRITTEN, true)), // largest first
            selected: RefCell::default(),
            updating: Cell::new(false),
            points: RefCell::new(VecDeque::with_capacity(GRAPH_POINTS)),
            summary: RefCell::default(),
        }
    }
}

#[derive(Clone, Copy, Default)]
pub struct Controls {
    summary: HWND,
    graph: HWND,
    pub list: HWND,
}

impl Controls {
    pub fn create(parent: HWND, inner_ptr: isize, dpi: u32) -> Self {
        let summary = util::child(
            parent,
            windows::Win32::UI::Controls::WC_STATICW,
            "Collecting data…",
            util::SS_CENTERIMAGE | util::SS_ENDELLIPSIS,
            0,
            ID_SUMMARY,
        );
        let graph = graph::create(parent, ID_GRAPH, inner_ptr);
        let list = util::child(
            parent,
            WC_LISTVIEWW,
            "",
            LVS_REPORT | LVS_OWNERDATA | LVS_SHOWSELALWAYS | LVS_SINGLESEL | WS_TABSTOP.0,
            windows::Win32::UI::WindowsAndMessaging::WS_EX_CLIENTEDGE.0,
            ID_LIST,
        );
        let ex = LVS_EX_FULLROWSELECT | LVS_EX_DOUBLEBUFFER | LVS_EX_LABELTIP;
        send(list, LVM_SETEXTENDEDLISTVIEWSTYLE, ex as usize, ex as isize);
        for (i, (_, title, width, right)) in COLUMNS.iter().enumerate() {
            util::add_column(list, i, title, scale(*width, dpi), *right);
        }
        let c = Self { summary, graph, list };
        c.set_sort_arrow(WRITTEN, true);
        c
    }

    pub fn set_font(&self, font: HFONT) {
        util::set_font(self.summary, font);
        util::set_font(self.list, font);
        graph::set_font(self.graph, font);
    }

    pub fn show(&self, on: bool) {
        let cmd = if on { SW_SHOW } else { SW_HIDE };
        for h in [self.summary, self.graph, self.list] {
            // SAFETY: plain call on our own child windows.
            unsafe {
                let _ = ShowWindow(h, cmd);
            }
        }
    }

    pub fn layout(&self, r: RECT, dpi: u32) {
        let w = r.right - r.left;
        let line = scale(22, dpi);
        let graph_h = scale(150, dpi);
        let gap = scale(8, dpi);
        // SAFETY: plain geometry calls on our own child windows.
        unsafe {
            let _ = MoveWindow(self.summary, r.left, r.top, w, line, true);
            let y = r.top + line + gap / 2;
            let _ = MoveWindow(self.graph, r.left, y, w, graph_h, true);
            let y = y + graph_h + gap;
            let _ = MoveWindow(self.list, r.left, y, w, (r.bottom - y).max(0), true);
        }
    }

    pub fn rescale_columns(&self, old: u32, new: u32) {
        for i in 0..COLUMNS.len() {
            let w = send(self.list, LVM_GETCOLUMNWIDTH, i, 0) as i32;
            send(self.list, LVM_SETCOLUMNWIDTH, i, (w as i64 * new as i64 / old as i64) as isize);
        }
    }

    /// Show the sort arrow on `col` only.
    fn set_sort_arrow(&self, col: usize, desc: bool) {
        let header = HWND(send(self.list, LVM_GETHEADER, 0, 0) as *mut _);
        for i in 0..COLUMNS.len() {
            let mut item = HDITEMW { mask: HDI_FORMAT, ..Default::default() };
            send(header, HDM_GETITEMW, i, &mut item as *mut _ as isize);
            let mut fmt = item.fmt.0 & !(HDF_SORTUP.0 | HDF_SORTDOWN.0);
            if i == col {
                fmt |= if desc { HDF_SORTDOWN.0 } else { HDF_SORTUP.0 };
            }
            item.fmt = HEADER_CONTROL_FORMAT_FLAGS(fmt);
            send(header, HDM_SETITEMW, i, &item as *const _ as isize);
        }
    }
}

/// Take a worker snapshot: store rows and a graph point, redraw if visible.
pub fn update(inner: &Inner, snap: &Snapshot) {
    let limit = snap.limit_bytes.max(1) as f64;
    let mut rows: Vec<Row> = snap
        .apps
        .iter()
        .map(|a| Row {
            name: a.name.clone(),
            starter: starter_text(&a.starters()),
            procs: a.pid_count,
            written: a.volume_bytes,
            avg: a.bytes_per_sec,
            now: a.current_bps,
            percent: a.volume_bytes as f64 * 100.0 / limit,
            over: a.exceeded,
            ignored: a.whitelisted,
            writers: a.writers.clone(),
            more_writers: a.more_writers,
        })
        .collect();
    sort_rows(&mut rows, inner.activity.sort.get());
    *inner.activity.rows.borrow_mut() = rows;
    {
        let mut points = inner.activity.points.borrow_mut();
        if points.len() == GRAPH_POINTS {
            points.pop_front();
        }
        points.push_back(snap.total_bps);
    }
    *inner.activity.summary.borrow_mut() = Summary {
        total_bps: snap.total_bps,
        window: snap.window,
        limit_text: snap.limit_text.clone(),
        alerts_enabled: snap.alerts_enabled,
        error: snap.error.clone(),
        apps: snap.apps.len(),
        sample_secs: snap.sample_secs,
        scope: snap.scope,
    };
    if inner.visible() && inner.tab.get() == 0 {
        refresh(inner);
    }
}

/// "explorer.exe", or "explorer.exe +2" with two other starters.
fn starter_text(names: &[&str]) -> String {
    match names {
        [] => String::new(),
        [one] => one.to_string(),
        [first, rest @ ..] => format!("{first} +{}", rest.len()),
    }
}

fn sort_rows(rows: &mut [Row], (col, desc): (usize, bool)) {
    let col = COLUMNS[col.min(COLUMNS.len() - 1)].0;
    rows.sort_by(|a, b| {
        let o = a.cmp(b, col);
        if desc {
            o.reverse()
        } else {
            o
        }
    });
}

/// Redraw summary, graph and list from the stored data.
pub fn refresh(inner: &Inner) {
    let c = inner.c.get().act;
    refresh_summary(inner);
    // SAFETY: plain invalidation of our own child window.
    unsafe {
        let _ = InvalidateRect(Some(c.graph), None, false);
    }

    let st = &inner.activity;
    st.updating.set(true);
    let count = st.rows.borrow().len();
    send(
        c.list,
        LVM_SETITEMCOUNT,
        count,
        (LVSICF_NOINVALIDATEALL | LVSICF_NOSCROLL) as isize,
    );
    // Keep the selection on the same app, wherever sorting moved it.
    let index = {
        let selected = st.selected.borrow();
        selected
            .as_ref()
            .and_then(|name| st.rows.borrow().iter().position(|r| &r.name == name))
    };
    set_selection(c.list, index);
    // SAFETY: plain invalidation of our own child window.
    unsafe {
        let _ = InvalidateRect(Some(c.list), None, false);
    }
    st.updating.set(false);
}

const SEL_FOCUS: LIST_VIEW_ITEM_STATE_FLAGS = LIST_VIEW_ITEM_STATE_FLAGS(LVIS_SELECTED.0 | LVIS_FOCUSED.0);

fn set_selection(list: HWND, index: Option<usize>) {
    let clear = LVITEMW {
        stateMask: SEL_FOCUS,
        ..Default::default()
    };
    send(list, LVM_SETITEMSTATE, usize::MAX, &clear as *const _ as isize);
    if let Some(i) = index {
        let item = LVITEMW {
            state: SEL_FOCUS,
            stateMask: SEL_FOCUS,
            ..Default::default()
        };
        send(list, LVM_SETITEMSTATE, i, &item as *const _ as isize);
    }
}

pub fn refresh_summary(inner: &Inner) {
    let text = {
        let s = inner.activity.summary.borrow();
        if s.limit_text.is_empty() {
            return;
        }
        let alerts = if !s.alerts_enabled {
            "Alerts off"
        } else if inner.paused.get() {
            "Alerts paused"
        } else {
            "Alerts on"
        };
        let mut t = format!(
            "Writing now: {}    •    Apps that wrote in the last {}: {}    •    {} ({})",
            rate_text(s.total_bps),
            window_text(s.window),
            s.apps,
            alerts,
            s.limit_text,
        );
        if let Some(e) = &s.error {
            t = format!("⚠ {e}    •    {t}");
        }
        t
    };
    util::set_text(inner.c.get().act.summary, &text);
}

/// WM_NOTIFY from the list.
pub fn notify(inner: &Inner, lp: LPARAM) -> Option<LRESULT> {
    let st = &inner.activity;
    // SAFETY: lParam points to the structure matching each notification code.
    unsafe {
        let hdr = &*(lp.0 as *const NMHDR);
        match hdr.code {
            LVN_GETDISPINFOW => {
                let info = &mut *(lp.0 as *mut NMLVDISPINFOW);
                if (info.item.mask & LVIF_TEXT).0 != 0 {
                    let text = st.rows.try_borrow().ok().and_then(|rows| {
                        let row = rows.get(info.item.iItem as usize)?;
                        let col = COLUMNS.get(info.item.iSubItem as usize)?.0;
                        Some(row.cell(col))
                    });
                    util::copy_to(info.item.pszText, info.item.cchTextMax, &text.unwrap_or_default());
                }
                Some(LRESULT(0))
            }
            LVN_COLUMNCLICK => {
                let nm = &*(lp.0 as *const NMLISTVIEW);
                let col = nm.iSubItem.max(0) as usize;
                let (old_col, old_desc) = st.sort.get();
                // Names sort A→Z first, numbers largest first.
                let text = matches!(COLUMNS.get(col), Some((Col::Name | Col::Starter, ..)));
                let desc = if col == old_col { !old_desc } else { !text };
                st.sort.set((col, desc));
                sort_rows(&mut st.rows.borrow_mut(), (col, desc));
                inner.c.get().act.set_sort_arrow(col, desc);
                refresh(inner);
                Some(LRESULT(0))
            }
            LVN_ITEMCHANGED => {
                let nm = &*(lp.0 as *const NMLISTVIEW);
                if !st.updating.get() && (nm.uChanged & LVIF_STATE).0 != 0 {
                    let now_sel = nm.uNewState & LVIS_SELECTED.0 != 0;
                    let was_sel = nm.uOldState & LVIS_SELECTED.0 != 0;
                    if now_sel && !was_sel {
                        let name = st.rows.try_borrow().ok().and_then(|rows| {
                            rows.get(nm.iItem as usize).map(|r| r.name.clone())
                        });
                        *st.selected.borrow_mut() = name;
                    } else if !now_sel && was_sel {
                        *st.selected.borrow_mut() = None;
                    }
                }
                Some(LRESULT(0))
            }
            NM_DBLCLK => {
                show_details(inner);
                Some(LRESULT(0))
            }
            NM_CUSTOMDRAW => {
                let cd = &mut *(lp.0 as *mut NMLVCUSTOMDRAW);
                if cd.nmcd.dwDrawStage == CDDS_PREPAINT {
                    return Some(LRESULT(CDRF_NOTIFYITEMDRAW as isize));
                }
                if cd.nmcd.dwDrawStage == CDDS_ITEMPREPAINT {
                    let colour = st.rows.try_borrow().ok().and_then(|rows| {
                        let row = rows.get(cd.nmcd.dwItemSpec)?;
                        if row.over {
                            Some(COLORREF(0x002B_34C8)) // red
                        } else if row.ignored {
                            Some(COLORREF(0x0080_8080)) // grey
                        } else {
                            None
                        }
                    });
                    if let Some(c) = colour {
                        cd.clrText = c;
                        return Some(LRESULT(CDRF_NEWFONT as isize));
                    }
                }
                Some(LRESULT(CDRF_DODEFAULT as isize))
            }
            _ => None,
        }
    }
}

/// Right-click on the list: ignore / stop ignoring the selected app, show
/// what is known about its processes, or open its executable's Properties
/// (greyed out when there is no file, as for System, or not any more).
pub fn context_menu(inner: &Inner, mut x: i32, mut y: i32) {
    let Some(name) = inner.activity.selected.borrow().clone() else { return };
    let ignored = Config::load().map(|c| c.is_whitelisted(&name)).unwrap_or(false);
    let path = exe_path(&inner.activity, &name);
    const CMD: usize = 1;
    const PROPERTIES: usize = 2;
    const DETAILS: usize = 3;
    // SAFETY: a temporary popup menu owned and destroyed here.
    let chosen = unsafe {
        let Ok(menu) = CreatePopupMenu() else { return };
        let label = if ignored {
            format!("Stop ignoring {name}")
        } else {
            format!("Ignore {name} (never alert on it)")
        };
        let _ = AppendMenuW(menu, MF_STRING, CMD, &HSTRING::from(label));
        let _ = AppendMenuW(menu, MF_SEPARATOR, 0, None);
        let _ = AppendMenuW(menu, MF_STRING, DETAILS, &HSTRING::from("Details"));
        let flags = if path.is_some() { MF_STRING } else { MF_STRING | MF_GRAYED };
        let _ = AppendMenuW(menu, flags, PROPERTIES, &HSTRING::from("Properties"));
        if x == -1 && y == -1 {
            let mut p = POINT::default();
            let _ = GetCursorPos(&mut p);
            x = p.x;
            y = p.y;
        }
        let r = TrackPopupMenu(menu, TPM_RETURNCMD | TPM_RIGHTBUTTON, x, y, None, inner.hwnd.get(), None);
        let _ = DestroyMenu(menu);
        r.0 as usize
    };
    if chosen == DETAILS {
        show_details(inner);
        return;
    }
    if chosen == PROPERTIES {
        if let Some(path) = path {
            show_properties(inner.hwnd.get(), &path);
        }
        return;
    }
    if chosen != CMD {
        return;
    }
    let result = Config::load().and_then(|mut cfg| {
        if ignored {
            cfg.whitelist.retain(|w| !w.eq_ignore_ascii_case(&name));
        } else {
            cfg.whitelist.push(name.clone());
        }
        cfg.save()
    });
    match result {
        Ok(()) => {
            if inner.settings.dirty.get() {
                // Keep the unsaved edits, but saving them must not undo this.
                super::settings::sync_ignored(inner, &name, !ignored);
            } else {
                super::settings::load(inner);
            }
        }
        Err(e) => {
            // SAFETY: modal message box owned by our window.
            unsafe {
                MessageBoxW(
                    Some(inner.hwnd.get()),
                    &HSTRING::from(format!("{e:#}")),
                    &HSTRING::from("SSD Write Monitor"),
                    MB_OK | MB_ICONERROR,
                );
            }
        }
    }
}

/// Path of an app's executable, if one of its writing processes' files still
/// exists. None for processes without a file (System, Registry, ...).
fn exe_path(st: &State, name: &str) -> Option<String> {
    let paths: Vec<String> = {
        let rows = st.rows.borrow();
        let row = rows.iter().find(|r| r.name == name)?;
        row.writers.iter().filter_map(|w| w.proc.id.path.clone()).collect()
    };
    let mut tried = HashSet::new();
    paths.into_iter().filter(|p| tried.insert(p.clone())).find(|p| std::path::Path::new(p).is_file())
}

/// Open the Details window for the selected app.
fn show_details(inner: &Inner) {
    let st = &inner.activity;
    let Some(name) = st.selected.borrow().clone() else { return };
    let window = st.summary.borrow().window;
    let found = {
        let rows = st.rows.borrow();
        rows.iter().find(|r| r.name == name).map(|r| (r.written, r.writers.clone(), r.more_writers))
    };
    let Some((written, writers, more_writers)) = found else { return };
    details::show(inner, &details::Subject { name: &name, written, window, writers: &writers, more_writers });
}

/// Explorer's Properties dialog for a file (modeless; it runs on its own).
fn show_properties(owner: HWND, path: &str) {
    use windows::Win32::System::Com::{CoInitializeEx, COINIT_APARTMENTTHREADED};
    use windows::Win32::UI::Shell::{SHObjectProperties, SHOP_FILEPATH};
    // SAFETY: COM stays initialised on this (GUI) thread for the shell's
    // property sheet; the path is a valid wide string for the call.
    unsafe {
        let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
        if !SHObjectProperties(Some(owner), SHOP_FILEPATH, &HSTRING::from(path), None).as_bool() {
            MessageBoxW(
                Some(owner),
                &HSTRING::from(format!("Could not open the properties of {path}")),
                &HSTRING::from("SSD Write Monitor"),
                MB_OK | MB_ICONERROR,
            );
        }
    }
}
