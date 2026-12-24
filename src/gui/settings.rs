//! Settings tab: edits `config.toml` (the worker picks changes up within a
//! few seconds) and "Start with Windows" (the elevated logon task).

use super::util::{self, get_text, is_checked, scale, send, set_checked, set_text, text_width};
use super::{GuiEvent, Inner};
use crate::config::{Config, Sender};
use crate::{alerts, elevation};
use std::cell::Cell;
use windows::Win32::Foundation::{HWND, RECT};
use windows::Win32::Graphics::Gdi::HFONT;
use windows::Win32::UI::Controls::{WC_BUTTONW, WC_EDITW, WC_LISTBOXW, WC_STATICW};
use windows::Win32::UI::WindowsAndMessaging::{
    MoveWindow, ShowWindow, BN_CLICKED, BS_AUTOCHECKBOX, BS_PUSHBUTTON, EN_CHANGE,
    ES_AUTOHSCROLL, ES_NUMBER, ES_RIGHT, LBS_NOINTEGRALHEIGHT, LBS_NOTIFY, LB_ADDSTRING,
    LB_DELETESTRING, LB_GETCOUNT, LB_GETCURSEL, LB_GETTEXT, LB_GETTEXTLEN, LB_RESETCONTENT,
    SW_HIDE, SW_SHOW, WS_EX_CLIENTEDGE, WS_TABSTOP, WS_VSCROLL,
};

const ID_ENABLED: u16 = 130;
const ID_AMOUNT: u16 = 131;
const ID_INTERVAL: u16 = 132;
const ID_COOLDOWN: u16 = 133;
const ID_SAMPLE: u16 = 134;
const ID_POWERSHELL: u16 = 135;
const ID_AUTOSTART: u16 = 136;
const ID_IGNORED: u16 = 137;
const ID_REMOVE: u16 = 138;
const ID_NEW: u16 = 139;
const ID_ADD: u16 = 140;
const ID_SAVE: u16 = 141;
const ID_REVERT: u16 = 142;
const ID_TEST: u16 = 143;
const ID_LABEL: u16 = 150; // static labels (not addressed individually)

#[derive(Default)]
pub struct State {
    /// Unsaved edits on the page.
    pub dirty: Cell<bool>,
    /// Set while controls are filled programmatically (ignore EN_CHANGE).
    loading: Cell<bool>,
}

#[derive(Clone, Copy, Default)]
pub struct Controls {
    enabled: HWND,
    l_amount: HWND,
    amount: HWND,
    l_within: HWND,
    interval: HWND,
    l_minutes: HWND,
    l_cooldown: HWND,
    cooldown: HWND,
    l_minutes2: HWND,
    l_sample: HWND,
    sample: HWND,
    l_seconds: HWND,
    powershell: HWND,
    autostart: HWND,
    l_ignored: HWND,
    ignored: HWND,
    remove: HWND,
    new: HWND,
    add: HWND,
    save: HWND,
    revert: HWND,
    test: HWND,
    status: HWND,
}

impl Controls {
    pub fn create(p: HWND) -> Self {
        let label = |t: &str| util::child(p, WC_STATICW, t, util::SS_CENTERIMAGE, 0, ID_LABEL);
        let check = |t: &str, id| util::child(p, WC_BUTTONW, t, BS_AUTOCHECKBOX as u32 | WS_TABSTOP.0, 0, id);
        let edit = |id, extra: i32| {
            util::child(p, WC_EDITW, "", (ES_AUTOHSCROLL | extra) as u32 | WS_TABSTOP.0, WS_EX_CLIENTEDGE.0, id)
        };
        let button = |t: &str, id| util::child(p, WC_BUTTONW, t, BS_PUSHBUTTON as u32 | WS_TABSTOP.0, 0, id);
        Self {
            enabled: check("Show a notification when an app writes too much", ID_ENABLED),
            l_amount: label("Alert when one app writes more than"),
            amount: edit(ID_AMOUNT, ES_RIGHT),
            l_within: label("GiB within"),
            interval: edit(ID_INTERVAL, ES_RIGHT | ES_NUMBER),
            l_minutes: label("minutes"),
            l_cooldown: label("Don't repeat an alert for the same app within"),
            cooldown: edit(ID_COOLDOWN, ES_RIGHT | ES_NUMBER),
            l_minutes2: label("minutes"),
            l_sample: label("Update the totals every"),
            sample: edit(ID_SAMPLE, ES_RIGHT | ES_NUMBER),
            l_seconds: label("seconds"),
            powershell: check(
                "Send notifications as \"Windows PowerShell\" (use this if notifications don't appear)",
                ID_POWERSHELL,
            ),
            autostart: check("Start with Windows (with administrator rights, no prompt)", ID_AUTOSTART),
            l_ignored: label("Ignored applications (never alerted on):"),
            ignored: util::child(
                p,
                WC_LISTBOXW,
                "",
                (LBS_NOTIFY | LBS_NOINTEGRALHEIGHT) as u32 | WS_VSCROLL.0 | WS_TABSTOP.0,
                WS_EX_CLIENTEDGE.0,
                ID_IGNORED,
            ),
            remove: button("Remove", ID_REMOVE),
            new: edit(ID_NEW, 0),
            add: button("Add", ID_ADD),
            save: button("Save", ID_SAVE),
            revert: button("Revert", ID_REVERT),
            test: button("Send test notification", ID_TEST),
            status: label(""),
        }
    }

    fn all(&self) -> [HWND; 23] {
        [
            self.enabled, self.l_amount, self.amount, self.l_within, self.interval, self.l_minutes,
            self.l_cooldown, self.cooldown, self.l_minutes2, self.l_sample, self.sample,
            self.l_seconds, self.powershell, self.autostart, self.l_ignored, self.ignored,
            self.remove, self.new, self.add, self.save, self.revert, self.test, self.status,
        ]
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

    pub fn layout(&self, r: RECT, dpi: u32, font: HFONT) {
        let s = |v| scale(v, dpi);
        let row_h = s(24);
        let pitch = s(34);
        let gap = s(6);
        let place = |h: HWND, x: i32, y: i32, w: i32, height: i32| {
            // SAFETY: plain geometry call on our own child window.
            unsafe {
                let _ = MoveWindow(h, x, y, w, height, true);
            }
        };
        // A row of labels and edits laid out left to right.
        let flow = |y: i32, items: &[(HWND, Option<i32>)]| {
            let mut x = r.left;
            for &(h, edit_w) in items {
                let w = edit_w.unwrap_or_else(|| text_width(font, &get_text(h)) + s(4));
                place(h, x, y, w, row_h);
                x += w + gap;
            }
        };
        let full = r.right - r.left;
        // Check boxes: box + text, not the whole row.
        let check_w = |h: HWND| (text_width(font, &get_text(h)) + s(28)).min(full);
        let mut y = r.top + s(4);
        place(self.enabled, r.left, y, check_w(self.enabled), row_h);
        y += pitch;
        flow(y, &[
            (self.l_amount, None),
            (self.amount, Some(s(64))),
            (self.l_within, None),
            (self.interval, Some(s(52))),
            (self.l_minutes, None),
        ]);
        y += pitch;
        flow(y, &[(self.l_cooldown, None), (self.cooldown, Some(s(52))), (self.l_minutes2, None)]);
        y += pitch;
        flow(y, &[(self.l_sample, None), (self.sample, Some(s(52))), (self.l_seconds, None)]);
        y += pitch;
        place(self.powershell, r.left, y, check_w(self.powershell), row_h);
        y += pitch;
        place(self.autostart, r.left, y, check_w(self.autostart), row_h);
        y += pitch + s(4);
        place(self.l_ignored, r.left, y, full, row_h);
        y += row_h + s(2);

        let list_w = s(300);
        let btn_w = s(110);
        let btn_h = s(26);
        let bottom_row = r.bottom - btn_h;
        let list_h = (bottom_row - s(16) - btn_h - gap - y).clamp(s(60), s(220));
        place(self.ignored, r.left, y, list_w, list_h);
        place(self.remove, r.left + list_w + gap, y, btn_w, btn_h);
        let y2 = y + list_h + gap;
        place(self.new, r.left, y2, list_w, btn_h);
        place(self.add, r.left + list_w + gap, y2, btn_w, btn_h);

        let mut x = r.left;
        for (h, w) in [(self.save, s(90)), (self.revert, s(90)), (self.test, s(170))] {
            place(h, x, bottom_row, w, btn_h);
            x += w + gap;
        }
        place(self.status, x + gap, bottom_row, (r.right - x - gap).max(0), btn_h);
    }
}

fn list_items(list: HWND) -> Vec<String> {
    let n = send(list, LB_GETCOUNT, 0, 0).max(0) as usize;
    (0..n)
        .map(|i| {
            let len = send(list, LB_GETTEXTLEN, i, 0).max(0) as usize;
            let mut buf = vec![0u16; len + 1];
            send(list, LB_GETTEXT, i, buf.as_mut_ptr() as isize);
            String::from_utf16_lossy(&buf[..len])
        })
        .collect()
}

fn add_item(list: HWND, text: &str) {
    let w = util::wide(text);
    send(list, LB_ADDSTRING, 0, w.as_ptr() as isize);
}

fn fmt_num(v: f64) -> String {
    let s = format!("{v:.2}");
    s.trim_end_matches('0').trim_end_matches('.').to_string()
}

/// Fill the page from the config file and the task state.
pub fn load(inner: &Inner) {
    let c = inner.c.get().set;
    let st = &inner.settings;
    st.loading.set(true);
    let (cfg, error) = match Config::load() {
        Ok(cfg) => (cfg, None),
        Err(e) => (Config::default(), Some(format!("Settings file has errors, showing defaults: {e:#}"))),
    };
    set_checked(c.enabled, cfg.alert.enabled);
    set_text(c.amount, &fmt_num(cfg.alert.amount_gib));
    set_text(c.interval, &cfg.alert.interval_minutes.to_string());
    set_text(c.cooldown, &cfg.alert.cooldown_minutes.to_string());
    set_text(c.sample, &cfg.monitor.sample_seconds.to_string());
    set_checked(c.powershell, cfg.alert.sender == Sender::Powershell);
    set_checked(c.autostart, elevation::task_exists());
    send(c.ignored, LB_RESETCONTENT, 0, 0);
    for name in &cfg.whitelist {
        add_item(c.ignored, name);
    }
    set_text(c.new, "");
    set_text(c.status, error.as_deref().unwrap_or(""));
    st.dirty.set(false);
    st.loading.set(false);
}

/// The tray changed "Start with Windows".
pub fn sync_autostart(inner: &Inner, on: bool) {
    inner.settings.loading.set(true);
    set_checked(inner.c.get().set.autostart, on);
    inner.settings.loading.set(false);
}

/// The Activity tab ignored `name`, or stopped ignoring it, while this page
/// has unsaved changes: change only that entry of the list.
pub fn sync_ignored(inner: &Inner, name: &str, on: bool) {
    let list = inner.c.get().set.ignored;
    let items = list_items(list);
    if on {
        if !items.iter().any(|n| n.eq_ignore_ascii_case(name)) {
            add_item(list, name);
        }
    } else {
        // From the end, so that the remaining indexes stay valid.
        for (i, _) in items.iter().enumerate().rev().filter(|(_, n)| n.eq_ignore_ascii_case(name)) {
            send(list, LB_DELETESTRING, i, 0);
        }
    }
}

fn mark_dirty(inner: &Inner) {
    if !inner.settings.loading.get() && !inner.settings.dirty.replace(true) {
        set_text(inner.c.get().set.status, "Unsaved changes");
    }
}

fn parse_page(c: &Controls) -> Result<Config, String> {
    let num = |h: HWND, what: &str, min: u64, max: u64| -> Result<u64, String> {
        let t = get_text(h);
        match t.trim().parse::<u64>() {
            Ok(v) if (min..=max).contains(&v) => Ok(v),
            _ => Err(format!("{what} must be a whole number from {min} to {max}.")),
        }
    };
    let amount_text = get_text(c.amount).trim().replace(',', ".");
    let amount = match amount_text.parse::<f64>() {
        Ok(v) if v > 0.0 && v.is_finite() => v,
        _ => return Err("The amount must be a number of GiB greater than 0.".into()),
    };
    let mut cfg = Config::load().unwrap_or_default();
    cfg.alert.enabled = is_checked(c.enabled);
    cfg.alert.amount_gib = amount;
    cfg.alert.interval_minutes = num(c.interval, "The time window", 1, 7 * 24 * 60)?;
    cfg.alert.cooldown_minutes = num(c.cooldown, "The repeat interval", 1, 7 * 24 * 60)?;
    cfg.monitor.sample_seconds = num(c.sample, "The update interval", 1, 3600)?;
    cfg.alert.sender = if is_checked(c.powershell) { Sender::Powershell } else { Sender::App };
    cfg.whitelist = list_items(c.ignored);
    Ok(cfg)
}

fn save(inner: &Inner) {
    let c = inner.c.get().set;
    let cfg = match parse_page(&c) {
        Ok(cfg) => cfg,
        Err(msg) => {
            set_text(c.status, &format!("Not saved: {msg}"));
            return;
        }
    };
    if let Err(e) = cfg.save() {
        set_text(c.status, &format!("Not saved: {e:#}"));
        return;
    }
    let want = is_checked(c.autostart);
    let mut note = "Saved. Changes apply within a few seconds.".to_string();
    if want != elevation::task_exists() {
        let r = if want { elevation::create_task() } else { elevation::delete_task() };
        if let Err(e) = r {
            note = format!("Saved, but \"Start with Windows\" was not changed: {e:#}");
        }
        inner.events.borrow_mut().push(GuiEvent::AutostartChanged);
        sync_autostart(inner, elevation::task_exists());
    }
    inner.settings.dirty.set(false);
    set_text(c.status, &note);
}

/// WM_COMMAND for this tab. Returns true if handled.
pub fn command(inner: &Inner, id: u16, code: u32) -> bool {
    let c = inner.c.get().set;
    match (id, code) {
        (ID_AMOUNT | ID_INTERVAL | ID_COOLDOWN | ID_SAMPLE, EN_CHANGE) => mark_dirty(inner),
        (ID_ENABLED | ID_POWERSHELL | ID_AUTOSTART, BN_CLICKED) => mark_dirty(inner),
        (ID_ADD, BN_CLICKED) => {
            let name = get_text(c.new).trim().to_string();
            if !name.is_empty() && !list_items(c.ignored).iter().any(|n| n.eq_ignore_ascii_case(&name)) {
                add_item(c.ignored, &name);
                mark_dirty(inner);
            }
            set_text(c.new, "");
        }
        (ID_REMOVE, BN_CLICKED) => {
            let sel = send(c.ignored, LB_GETCURSEL, 0, 0);
            if sel >= 0 {
                send(c.ignored, LB_DELETESTRING, sel as usize, 0);
                mark_dirty(inner);
            }
        }
        (ID_SAVE, BN_CLICKED) => save(inner),
        (ID_REVERT, BN_CLICKED) => load(inner),
        (ID_TEST, BN_CLICKED) => {
            alerts::notify_test();
            set_text(c.status, "Test notification sent.");
        }
        _ => return false,
    }
    true
}
