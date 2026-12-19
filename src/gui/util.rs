//! Small Win32 helpers shared by the window and its tabs.

use windows::core::{HSTRING, PCWSTR, PWSTR};
use windows::Win32::Foundation::{HWND, LPARAM, SIZE, WPARAM};
use windows::Win32::Graphics::Gdi::{GetDC, GetTextExtentPoint32W, ReleaseDC, SelectObject, HFONT};
use windows::Win32::UI::Controls::{
    LVCFMT_LEFT, LVCFMT_RIGHT, LVCF_FMT, LVCF_TEXT, LVCF_WIDTH, LVCOLUMNW, LVM_INSERTCOLUMNW,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, GetWindowTextLengthW, GetWindowTextW, SendMessageW, SetWindowTextW,
    BM_GETCHECK, BM_SETCHECK, HMENU, WINDOW_EX_STYLE, WINDOW_STYLE, WM_SETFONT, WS_CHILD,
    WS_VISIBLE,
};

/// Static-control styles (defined here to avoid another `windows` feature).
pub const SS_CENTERIMAGE: u32 = 0x0200;
pub const SS_ENDELLIPSIS: u32 = 0x4000;

pub fn send(hwnd: HWND, msg: u32, w: usize, l: isize) -> isize {
    // SAFETY: SendMessageW is safe to call with any window handle; callers pass
    // pointers in `l` only for messages whose structures outlive the call.
    unsafe { SendMessageW(hwnd, msg, Some(WPARAM(w)), Some(LPARAM(l))).0 }
}

/// Null-terminated UTF-16 copy of `s`.
pub fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

/// Create a child control. `id` becomes the control id reported in WM_COMMAND.
pub fn child(
    parent: HWND,
    class: PCWSTR,
    text: &str,
    style: u32,
    ex_style: u32,
    id: u16,
) -> HWND {
    // SAFETY: plain window creation; the strings live across the call.
    unsafe {
        CreateWindowExW(
            WINDOW_EX_STYLE(ex_style),
            class,
            &HSTRING::from(text),
            WINDOW_STYLE(style) | WS_CHILD | WS_VISIBLE,
            0,
            0,
            10,
            10,
            Some(parent),
            Some(HMENU(id as usize as *mut _)),
            None,
            None,
        )
        .unwrap_or_default()
    }
}

pub fn set_font(hwnd: HWND, font: HFONT) {
    send(hwnd, WM_SETFONT, font.0 as usize, 1);
}

pub fn set_text(hwnd: HWND, text: &str) {
    // SAFETY: valid string for the duration of the call.
    unsafe {
        let _ = SetWindowTextW(hwnd, &HSTRING::from(text));
    }
}

pub fn get_text(hwnd: HWND) -> String {
    // SAFETY: the buffer is sized from the reported text length.
    unsafe {
        let len = GetWindowTextLengthW(hwnd).max(0) as usize;
        let mut buf = vec![0u16; len + 1];
        let n = GetWindowTextW(hwnd, &mut buf).max(0) as usize;
        String::from_utf16_lossy(&buf[..n])
    }
}

pub fn is_checked(hwnd: HWND) -> bool {
    send(hwnd, BM_GETCHECK, 0, 0) == 1
}

pub fn set_checked(hwnd: HWND, checked: bool) {
    send(hwnd, BM_SETCHECK, checked as usize, 0);
}

/// Width in pixels of `text` drawn with `font`.
pub fn text_width(font: HFONT, text: &str) -> i32 {
    // SAFETY: screen DC borrowed and released; the old font is restored.
    unsafe {
        let dc = GetDC(None);
        let old = SelectObject(dc, font.into());
        let w: Vec<u16> = text.encode_utf16().collect();
        let mut size = SIZE::default();
        let _ = GetTextExtentPoint32W(dc, &w, &mut size);
        SelectObject(dc, old);
        ReleaseDC(None, dc);
        size.cx
    }
}

/// Add a report-view column.
pub fn add_column(list: HWND, index: usize, title: &str, width: i32, right: bool) {
    let mut text = wide(title);
    let col = LVCOLUMNW {
        mask: LVCF_TEXT | LVCF_WIDTH | LVCF_FMT,
        fmt: if right { LVCFMT_RIGHT } else { LVCFMT_LEFT },
        cx: width,
        pszText: PWSTR(text.as_mut_ptr()),
        ..Default::default()
    };
    send(list, LVM_INSERTCOLUMNW, index, &col as *const _ as isize);
}

/// Copy `text` into a buffer provided by a control (e.g. LVN_GETDISPINFO).
pub fn copy_to(dst: PWSTR, cap: i32, text: &str) {
    if dst.is_null() || cap <= 0 {
        return;
    }
    let cap = cap as usize;
    let mut n = 0;
    for (i, u) in text.encode_utf16().take(cap - 1).enumerate() {
        // SAFETY: i < cap - 1, within the control's buffer.
        unsafe { *dst.0.add(i) = u };
        n = i + 1;
    }
    // SAFETY: n <= cap - 1.
    unsafe { *dst.0.add(n) = 0 };
}

/// Scale a 96-DPI length to `dpi`.
pub fn scale(v: i32, dpi: u32) -> i32 {
    (v as i64 * dpi as i64 / 96) as i32
}

/// "12.3 MiB/s"-style rate.
pub fn rate_text(bps: f64) -> String {
    format!("{}/s", crate::alerts::human_bytes(bps.max(0.0) as u64))
}
