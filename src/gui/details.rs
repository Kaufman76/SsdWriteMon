//! Details window: which processes are behind an application's writes, where
//! they ran from and who started them. Plain text, so it can be copied.

use super::util::{self, scale, send};
use super::Inner;
use crate::alerts::{human_bytes, local_time, window_text};
use crate::engine::WriterStat;
use crate::procinfo::Id;
use std::time::Duration;
use windows::core::{w, HSTRING, PCWSTR};
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, RECT, WPARAM};
use windows::Win32::Graphics::Gdi::{GetSysColorBrush, COLOR_WINDOW};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Controls::{EM_SETLIMITTEXT, EM_SETSEL, EM_SETTABSTOPS, WC_EDITW};
use windows::Win32::UI::Input::KeyboardAndMouse::{GetKeyState, SetFocus, VK_CONTROL, VK_ESCAPE};
use windows::Win32::UI::WindowsAndMessaging::*;

const CLASS: PCWSTR = w!("SsdWriteMon.Details");
const ID_TEXT: u16 = 400;

/// What the window shows about one application.
pub struct Subject<'a> {
    pub name: &'a str,
    pub written: u64,
    pub window: Duration,
    pub writers: &'a [WriterStat],
    pub more_writers: bool,
}

/// Show the details of an application, in the window already open if any.
pub fn show(inner: &Inner, subject: &Subject) {
    let Some(hwnd) = window(inner) else { return };
    util::set_text(hwnd, &format!("{} - details", subject.name));
    // SAFETY: plain calls on our own window and its child.
    unsafe {
        let Ok(edit) = GetDlgItem(Some(hwnd), i32::from(ID_TEXT)) else { return };
        util::set_font(edit, inner.font.get());
        // In dialog units: a quarter of the average character width.
        let tab = 70u32;
        send(edit, EM_SETTABSTOPS, 1, &tab as *const _ as isize);
        util::set_text(edit, &text(subject));
        let _ = ShowWindow(hwnd, if IsIconic(hwnd).as_bool() { SW_RESTORE } else { SW_SHOW });
        let _ = SetForegroundWindow(hwnd);
        let _ = SetFocus(Some(edit));
        send(edit, EM_SETSEL, 0, 0);
    }
}

/// Esc closes the window, Ctrl+A selects all. True if the message was one of
/// these.
pub fn translate(inner: &Inner, msg: &MSG) -> bool {
    let hwnd = inner.details.get();
    // SAFETY: plain queries and calls on our own window.
    unsafe {
        if msg.message != WM_KEYDOWN || hwnd.is_invalid() || GetAncestor(msg.hwnd, GA_ROOT) != hwnd {
            return false;
        }
        if msg.wParam.0 == usize::from(VK_ESCAPE.0) {
            let _ = ShowWindow(hwnd, SW_HIDE);
            return true;
        }
        if msg.wParam.0 == usize::from(b'A') && GetKeyState(i32::from(VK_CONTROL.0)) < 0 {
            send(msg.hwnd, EM_SETSEL, 0, -1);
            return true;
        }
        false
    }
}

/// The window, created on first use. It belongs to the main window, which
/// takes it along when it is destroyed.
fn window(inner: &Inner) -> Option<HWND> {
    let old = inner.details.get();
    if !old.is_invalid() {
        return Some(old);
    }
    let owner = inner.hwnd.get();
    let dpi = inner.dpi.get();
    // SAFETY: standard class registration and window creation.
    unsafe {
        let hinst = GetModuleHandleW(PCWSTR::null()).ok()?;
        let class = WNDCLASSEXW {
            cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
            lpfnWndProc: Some(wndproc),
            hInstance: hinst.into(),
            hCursor: LoadCursorW(None, IDC_ARROW).unwrap_or_default(),
            hbrBackground: GetSysColorBrush(COLOR_WINDOW),
            lpszClassName: CLASS,
            ..Default::default()
        };
        RegisterClassExW(&class);
        let mut r = RECT::default();
        let _ = GetWindowRect(owner, &mut r);
        let (w, h) = (scale(760, dpi), scale(440, dpi));
        let hwnd = CreateWindowExW(
            WS_EX_DLGMODALFRAME,
            CLASS,
            &HSTRING::new(),
            WS_OVERLAPPED | WS_CAPTION | WS_SYSMENU | WS_THICKFRAME | WS_MAXIMIZEBOX | WS_CLIPCHILDREN,
            r.left + (r.right - r.left - w) / 2,
            r.top + (r.bottom - r.top - h) / 2,
            w,
            h,
            Some(owner),
            None,
            Some(hinst.into()),
            None,
        )
        .ok()?;
        let style = (ES_MULTILINE | ES_READONLY | ES_AUTOVSCROLL) as u32 | WS_VSCROLL.0 | WS_TABSTOP.0;
        let edit = util::child(hwnd, WC_EDITW, "", style, 0, ID_TEXT);
        send(edit, EM_SETLIMITTEXT, 0, 0); // as much as possible
        layout(hwnd);
        inner.details.set(hwnd);
        Some(hwnd)
    }
}

fn layout(hwnd: HWND) {
    // SAFETY: plain geometry calls on our own window and its child.
    unsafe {
        let mut r = RECT::default();
        let _ = GetClientRect(hwnd, &mut r);
        if let Ok(edit) = GetDlgItem(Some(hwnd), i32::from(ID_TEXT)) {
            let m = 8;
            let _ = MoveWindow(edit, m, m, (r.right - m).max(0), (r.bottom - m).max(0), true);
        }
    }
}

extern "system" fn wndproc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    // SAFETY: plain calls on the window the message is for.
    unsafe {
        match msg {
            WM_SIZE => layout(hwnd),
            // Kept for the next time.
            WM_CLOSE => {
                let _ = ShowWindow(hwnd, SW_HIDE);
            }
            // White like the list, not grey like a disabled field.
            WM_CTLCOLORSTATIC => return LRESULT(GetSysColorBrush(COLOR_WINDOW).0 as isize),
            _ => return DefWindowProcW(hwnd, msg, wp, lp),
        }
        LRESULT(0)
    }
}

fn text(s: &Subject) -> String {
    let mut lines = vec![format!(
        "{} wrote {} in the last {}.",
        s.name,
        human_bytes(s.written),
        window_text(s.window)
    )];
    if s.writers.is_empty() {
        lines.push("Nothing is known about its processes.".into());
    }
    for w in s.writers {
        let p = &w.proc;
        let mut field = |label: &str, value: Option<&str>| {
            if let Some(v) = value {
                lines.push(format!("{label}\t{v}"));
            }
        };
        field("", Some(""));
        field("Program:", Some(p.id.path.as_deref().unwrap_or(&p.id.name)));
        field("Process ID:", Some(&p.id.pid.to_string()));
        field("Written:", Some(&human_bytes(w.volume_bytes)));
        field("Started:", local_time(p.id.started).as_deref());
        let exited = p.exited().map(|t| local_time(t).unwrap_or_else(|| "yes".into()));
        field("Exited:", Some(exited.as_deref().unwrap_or("still running")));
        for (i, a) in p.ancestors().iter().enumerate() {
            field(if i == 0 { "Started by:" } else { "  which was by:" }, Some(&starter_text(a)));
        }
        if p.starter_unknown() {
            field("Started by:", Some("unknown (it had already exited)"));
        }
        if let Some(d) = p.details() {
            field("Description:", d.version.description.as_deref());
            field("Product:", d.version.product.as_deref());
            field("Company:", d.version.company.as_deref());
            field("Version:", d.version.version.as_deref());
            field("Command line:", d.command_line.as_deref());
        }
    }
    if s.more_writers {
        lines.push(String::new());
        lines.push("Processes that wrote less are not listed.".into());
    }
    // The text comes from other programs: keep each value on its line.
    let clean = |l: &String| l.replace(['\r', '\n', '\0'], " ").trim_end().to_string();
    lines.iter().map(clean).collect::<Vec<_>>().join("\r\n")
}

fn starter_text(a: &Id) -> String {
    format!("{} (process {})", a.path.as_deref().unwrap_or(&a.name), a.pid)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::procinfo::Proc;

    #[test]
    fn describes_a_process_that_is_gone() {
        let writers = [WriterStat {
            proc: Proc::for_test(7, "setup.tmp", &["installer.exe", "explorer.exe"]),
            volume_bytes: 2048,
        }];
        let t = text(&Subject {
            name: "setup.tmp",
            written: 4096,
            window: Duration::from_secs(120),
            writers: &writers,
            more_writers: true,
        });
        let lines: Vec<&str> = t.split("\r\n").collect();
        assert_eq!(lines[0], "setup.tmp wrote 4.0 KiB in the last 2 min.");
        assert!(lines.contains(&"Program:\tC:\\setup.tmp"));
        assert!(lines.contains(&"Written:\t2.0 KiB"));
        assert!(lines.contains(&"Started by:\tC:\\installer.exe (process 1)"));
        assert!(lines.contains(&"  which was by:\tC:\\explorer.exe (process 1)"));
        assert_eq!(*lines.last().unwrap(), "Processes that wrote less are not listed.");
    }
}
