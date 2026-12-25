//! Alerts tab: the alert history from `alerts.log`, newest first.

use super::util::{self, scale, send};
use super::Inner;
use crate::config::Config;
use std::cell::Cell;
use std::time::SystemTime;
use windows::core::{HSTRING, PWSTR};
use windows::Win32::Foundation::{HWND, RECT};
use windows::Win32::Graphics::Gdi::HFONT;
use windows::Win32::UI::Controls::*;
use windows::Win32::UI::WindowsAndMessaging::{
    MessageBoxW, MoveWindow, ShowWindow, BS_PUSHBUTTON, IDYES, MB_ICONQUESTION, MB_YESNO,
    SW_HIDE, SW_SHOW, WS_EX_CLIENTEDGE, WS_TABSTOP,
};

const ID_LIST: u16 = 120;
const ID_REFRESH: u16 = 121;
const ID_OPEN: u16 = 122;
const ID_CLEAR: u16 = 123;

const COLUMNS: [(&str, i32, bool); 5] = [
    ("Time", 150, false),
    ("Application", 230, false),
    ("Written", 110, true),
    ("Within", 80, true),
    ("Average rate", 110, true),
];

#[derive(Default)]
pub struct State {
    /// Size and modification time of the log when it was last read. Size alone
    /// isn't enough: the log is cut when it gets long.
    loaded: Cell<Option<(u64, SystemTime)>>,
}

#[derive(Clone, Copy, Default)]
pub struct Controls {
    list: HWND,
    refresh: HWND,
    open: HWND,
    clear: HWND,
}

impl Controls {
    pub fn create(parent: HWND, dpi: u32) -> Self {
        let list = util::child(
            parent,
            WC_LISTVIEWW,
            "",
            LVS_REPORT | LVS_SHOWSELALWAYS | LVS_NOSORTHEADER | WS_TABSTOP.0,
            WS_EX_CLIENTEDGE.0,
            ID_LIST,
        );
        let ex = LVS_EX_FULLROWSELECT | LVS_EX_DOUBLEBUFFER | LVS_EX_LABELTIP;
        send(list, LVM_SETEXTENDEDLISTVIEWSTYLE, ex as usize, ex as isize);
        for (i, (title, width, right)) in COLUMNS.iter().enumerate() {
            util::add_column(list, i, title, scale(*width, dpi), *right);
        }
        let button = |text: &str, id| {
            util::child(parent, WC_BUTTONW, text, BS_PUSHBUTTON as u32 | WS_TABSTOP.0, 0, id)
        };
        Self {
            list,
            refresh: button("Refresh", ID_REFRESH),
            open: button("Open log file", ID_OPEN),
            clear: button("Clear history…", ID_CLEAR),
        }
    }

    fn all(&self) -> [HWND; 4] {
        [self.list, self.refresh, self.open, self.clear]
    }

    pub fn set_font(&self, font: HFONT) {
        for h in self.all() {
            util::set_font(h, font);
        }
    }

    pub fn show(&self, on: bool) {
        for h in self.all() {
            // SAFETY: plain call on our own child windows.
            unsafe {
                let _ = ShowWindow(h, if on { SW_SHOW } else { SW_HIDE });
            }
        }
    }

    pub fn layout(&self, r: RECT, dpi: u32) {
        let bh = scale(26, dpi);
        let bw = scale(120, dpi);
        let gap = scale(8, dpi);
        let list_bottom = r.bottom - bh - gap;
        // SAFETY: plain geometry calls on our own child windows.
        unsafe {
            let _ = MoveWindow(self.list, r.left, r.top, r.right - r.left, (list_bottom - r.top).max(0), true);
            let y = r.bottom - bh;
            let _ = MoveWindow(self.refresh, r.left, y, bw, bh, true);
            let _ = MoveWindow(self.open, r.left + bw + gap, y, bw, bh, true);
            let _ = MoveWindow(self.clear, r.left + 2 * (bw + gap), y, bw, bh, true);
        }
    }

    pub fn rescale_columns(&self, old: u32, new: u32) {
        for i in 0..COLUMNS.len() {
            let w = send(self.list, LVM_GETCOLUMNWIDTH, i, 0) as i32;
            send(self.list, LVM_SETCOLUMNWIDTH, i, (w as i64 * new as i64 / old as i64) as isize);
        }
    }
}

/// One parsed line of `alerts.log`:
/// "2026-12-19 00:03:22  name  wrote 105.0 MiB in 5 s (20.7 MiB/s)".
fn parse(line: &str) -> Option<[String; 5]> {
    let (time, rest) = line.split_once("  ")?;
    let at = rest.rfind("  wrote ")?;
    let name = &rest[..at];
    let rest = &rest[at + "  wrote ".len()..];
    let (written, rest) = rest.split_once(" in ")?;
    let (within, rate) = rest.split_once(" (")?;
    let rate = rate.trim_end_matches(')');
    Some([time, name, written, within, rate].map(str::to_string))
}

/// Re-read the log if it changed (or always, when `force`).
fn load(inner: &Inner, force: bool) {
    let list = inner.c.get().hist.list;
    let Ok(path) = Config::log_path() else { return };
    let stamp = std::fs::metadata(&path).and_then(|m| Ok((m.len(), m.modified()?))).ok();
    if !force && stamp == inner.history.loaded.get() {
        return;
    }
    inner.history.loaded.set(stamp);
    let text = std::fs::read_to_string(&path).unwrap_or_default();
    send(list, LVM_DELETEALLITEMS, 0, 0);
    for (row, fields) in text.lines().rev().filter_map(parse).enumerate() {
        for (col, value) in fields.iter().enumerate() {
            let mut buf = util::wide(value);
            let mut item = LVITEMW {
                mask: LVIF_TEXT,
                iItem: row as i32,
                iSubItem: col as i32,
                pszText: PWSTR(buf.as_mut_ptr()),
                ..Default::default()
            };
            if col == 0 {
                send(list, LVM_INSERTITEMW, 0, &mut item as *mut _ as isize);
            } else {
                send(list, LVM_SETITEMTEXTW, row, &mut item as *mut _ as isize);
            }
        }
    }
}

/// Refresh the list if the Alerts tab is showing (otherwise on next show).
pub fn reload(inner: &Inner) {
    if inner.visible() && inner.tab.get() == 1 {
        load(inner, false);
    } else {
        inner.history.loaded.set(None);
    }
}

/// WM_COMMAND for this tab's buttons. Returns true if handled.
pub fn command(inner: &Inner, id: u16) -> bool {
    match id {
        ID_REFRESH => load(inner, true),
        ID_OPEN => {
            if let Ok(path) = Config::log_path() {
                if !path.exists() {
                    let _ = std::fs::write(&path, "");
                }
                let _ = std::process::Command::new("notepad.exe").arg(path).spawn();
            }
        }
        ID_CLEAR => {
            // SAFETY: modal confirmation owned by our window.
            let answer = unsafe {
                MessageBoxW(
                    Some(inner.hwnd.get()),
                    &HSTRING::from("Delete the whole alert history? This can't be undone."),
                    &HSTRING::from("SSD Write Monitor"),
                    MB_YESNO | MB_ICONQUESTION,
                )
            };
            if answer == IDYES {
                if let Ok(path) = Config::log_path() {
                    let _ = std::fs::write(path, "");
                }
                load(inner, true);
            }
        }
        _ => return false,
    }
    true
}

#[cfg(test)]
mod tests {
    #[test]
    fn parses_log_lines() {
        let f = super::parse("2026-12-19 00:03:22  Memory Compression  wrote 105.0 MiB in 5 s (20.7 MiB/s)")
            .unwrap();
        assert_eq!(f[0], "2026-12-19 00:03:22");
        assert_eq!(f[1], "Memory Compression");
        assert_eq!(f[2], "105.0 MiB");
        assert_eq!(f[3], "5 s");
        assert_eq!(f[4], "20.7 MiB/s");
    }
}
