//! Custom control: total write rate over time, Resource Monitor style.
//! Double-buffered drawing of the points kept by the Activity tab: GDI for
//! the grid and labels, GDI+ for the anti-aliased curve and its fill.

use super::activity::GRAPH_POINTS;
use super::util::{rate_text, wide};
use super::{inner_of, Inner};
use anyhow::{bail, Result};
use std::cell::Cell;
use windows::core::{w, PCWSTR};
use windows::Win32::Foundation::{COLORREF, HINSTANCE, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::Graphics::GdiPlus as gdip;
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, GetClientRect, LoadCursorW, RegisterClassExW,
    SetWindowLongPtrW, CS_HREDRAW, CS_VREDRAW, GWLP_USERDATA, HMENU, IDC_ARROW, WM_ERASEBKGND,
    WM_PAINT, WM_SETFONT, WNDCLASSEXW, WS_CHILD, WS_EX_CLIENTEDGE, WS_VISIBLE,
};

const CLASS: PCWSTR = w!("SsdWriteMon.Graph");

const BG: COLORREF = COLORREF(0x00FF_FFFF);
const GRID: COLORREF = COLORREF(0x00E8_E8E8);
const LINE: COLORREF = COLORREF(0x005B_9E2E); // #2e9e5b
const FILL: COLORREF = COLORREF(0x00DA_EFE0);
const TEXT: COLORREF = COLORREF(0x0050_5050);
// The same colours as ARGB, for GDI+.
const LINE_ARGB: u32 = 0xFF2E_9E5B;
const FILL_ARGB: u32 = 0xFFE0_EFDA;

thread_local! {
    /// Font for the graph labels (the graph has a single instance).
    static FONT: Cell<HFONT> = Cell::new(HFONT::default());
    /// GDI+ started (once, kept for the process lifetime); `None` = not tried.
    static GDIPLUS: Cell<Option<bool>> = const { Cell::new(None) };
}

/// Start GDI+ on first use; false if it is unavailable.
fn gdiplus_ready() -> bool {
    GDIPLUS.with(|g| {
        if let Some(ok) = g.get() {
            return ok;
        }
        let input = gdip::GdiplusStartupInput { GdiplusVersion: 1, ..Default::default() };
        let mut token = 0usize;
        // SAFETY: valid in/out pointers; the token is intentionally never
        // shut down (GDI+ stays loaded until the process exits).
        let ok = unsafe { gdip::GdiplusStartup(&mut token, &input, std::ptr::null_mut()) } == gdip::Ok;
        g.set(Some(ok));
        ok
    })
}

/// Anti-aliased filled area under the curve, then the curve. False if GDI+
/// could not draw (the caller falls back to plain GDI).
///
/// SAFETY: `dc` must be a valid device context; every GDI+ object created
/// here is deleted before returning.
unsafe fn draw_curve_aa(dc: HDC, pts: &[gdip::PointF], bottom: f32, width: f32) -> bool {
    if !gdiplus_ready() {
        return false;
    }
    unsafe {
        let mut g = std::ptr::null_mut();
        if gdip::GdipCreateFromHDC(dc, &mut g) != gdip::Ok {
            return false;
        }
        gdip::GdipSetSmoothingMode(g, gdip::SmoothingModeAntiAlias8x8);
        gdip::GdipSetPixelOffsetMode(g, gdip::PixelOffsetModeHalf);

        let mut area = pts.to_vec();
        area.push(gdip::PointF { X: pts[pts.len() - 1].X, Y: bottom });
        area.push(gdip::PointF { X: pts[0].X, Y: bottom });
        let mut brush = std::ptr::null_mut();
        if gdip::GdipCreateSolidFill(FILL_ARGB, &mut brush) == gdip::Ok {
            gdip::GdipFillPolygon(g, brush.cast(), area.as_ptr(), area.len() as i32, gdip::FillModeAlternate);
            gdip::GdipDeleteBrush(brush.cast());
        }
        let mut pen = std::ptr::null_mut();
        if gdip::GdipCreatePen1(LINE_ARGB, width, gdip::UnitPixel, &mut pen) == gdip::Ok {
            gdip::GdipSetPenLineJoin(pen, gdip::LineJoinRound);
            gdip::GdipDrawLines(g, pen, pts.as_ptr(), pts.len() as i32);
            gdip::GdipDeletePen(pen);
        }
        gdip::GdipDeleteGraphics(g);
    }
    true
}

pub fn register(hinst: HINSTANCE) -> Result<()> {
    // SAFETY: class registration with static strings and our window proc.
    unsafe {
        let class = WNDCLASSEXW {
            cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
            style: CS_HREDRAW | CS_VREDRAW,
            lpfnWndProc: Some(wndproc),
            hInstance: hinst,
            hCursor: LoadCursorW(None, IDC_ARROW).unwrap_or_default(),
            lpszClassName: CLASS,
            ..Default::default()
        };
        if RegisterClassExW(&class) == 0 {
            bail!("registering the graph class failed");
        }
    }
    Ok(())
}

pub fn create(parent: HWND, id: u16, inner_ptr: isize) -> HWND {
    // SAFETY: child window creation; GWLP_USERDATA gets the shared state.
    unsafe {
        let hwnd = CreateWindowExW(
            WS_EX_CLIENTEDGE,
            CLASS,
            PCWSTR::null(),
            WS_CHILD | WS_VISIBLE,
            0,
            0,
            10,
            10,
            Some(parent),
            Some(HMENU(id as usize as *mut _)),
            None,
            None,
        )
        .unwrap_or_default();
        SetWindowLongPtrW(hwnd, GWLP_USERDATA, inner_ptr);
        hwnd
    }
}

pub fn set_font(hwnd: HWND, font: HFONT) {
    super::util::send(hwnd, WM_SETFONT, font.0 as usize, 1);
}

/// Round up to 1, 2 or 5 × a power of ten of a binary unit (KiB, MiB, …).
fn nice_max(v: f64) -> f64 {
    let v = v.max(1024.0 * 1024.0); // at least 1 MiB/s
    let mut unit = 1.0;
    while v / unit >= 1024.0 {
        unit *= 1024.0;
    }
    let x = v / unit;
    let mut p = 1.0;
    while p * 10.0 <= x {
        p *= 10.0;
    }
    let step = [1.0, 2.0, 5.0, 10.0].into_iter().find(|s| s * p >= x).unwrap_or(10.0);
    step * p * unit
}

fn paint(hwnd: HWND, inner: &Inner) {
    // SAFETY: standard WM_PAINT handling with a memory DC; every GDI object
    // created here is selected out and deleted before returning.
    unsafe {
        let mut ps = PAINTSTRUCT::default();
        let dc = BeginPaint(hwnd, &mut ps);
        let mut rc = RECT::default();
        let _ = GetClientRect(hwnd, &mut rc);
        let (w, h) = (rc.right, rc.bottom);
        let mem = CreateCompatibleDC(Some(dc));
        let bmp = CreateCompatibleBitmap(dc, w.max(1), h.max(1));
        let old_bmp = SelectObject(mem, bmp.into());
        let old_font = SelectObject(mem, FONT.with(|f| f.get()).into());

        let bg = CreateSolidBrush(BG);
        FillRect(mem, &rc, bg);
        let _ = DeleteObject(bg.into());

        let points: Vec<f64> = inner
            .activity
            .points
            .try_borrow()
            .map(|p| p.iter().copied().collect())
            .unwrap_or_default();
        let max = nice_max(points.iter().copied().fold(0.0, f64::max));
        let dpi = inner.dpi.get();
        let pad = super::util::scale(4, dpi);
        let top = super::util::scale(20, dpi);
        let plot = RECT { left: pad, top, right: w - pad, bottom: h - pad };
        let ph = (plot.bottom - plot.top).max(1);
        let pw = (plot.right - plot.left).max(1);

        // Grid: four horizontal lines.
        let grid = CreatePen(PS_SOLID, 1, GRID);
        let old_pen = SelectObject(mem, grid.into());
        for i in 0..=4 {
            let y = plot.top + ph * i / 4;
            let _ = MoveToEx(mem, plot.left, y, None);
            let _ = LineTo(mem, plot.right, y);
        }

        // Newest point at the right edge.
        let step = pw as f64 / (GRAPH_POINTS - 1) as f64;
        let x0 = plot.right as f64 - step * (points.len().max(1) - 1) as f64;
        let line_w = super::util::scale(2, dpi).max(1);
        let pts_f: Vec<gdip::PointF> = points
            .iter()
            .enumerate()
            .map(|(i, v)| gdip::PointF {
                X: (x0 + step * i as f64) as f32,
                Y: (plot.bottom as f64 - (v / max).clamp(0.0, 1.0) * ph as f64) as f32,
            })
            .collect();
        let drawn = points.len() >= 2 && draw_curve_aa(mem, &pts_f, plot.bottom as f32, line_w as f32);
        if points.len() >= 2 && !drawn {
            let pts: Vec<POINT> = points
                .iter()
                .enumerate()
                .map(|(i, v)| POINT {
                    x: (x0 + step * i as f64).round() as i32,
                    y: plot.bottom - ((v / max).clamp(0.0, 1.0) * ph as f64).round() as i32,
                })
                .collect();
            let mut area = pts.clone();
            area.push(POINT { x: pts[pts.len() - 1].x, y: plot.bottom });
            area.push(POINT { x: pts[0].x, y: plot.bottom });
            let fill = CreateSolidBrush(FILL);
            let no_pen = GetStockObject(NULL_PEN);
            let old_brush = SelectObject(mem, fill.into());
            SelectObject(mem, no_pen);
            let _ = Polygon(mem, &area);
            SelectObject(mem, old_brush);
            let _ = DeleteObject(fill.into());

            let line = CreatePen(PS_SOLID, line_w, LINE);
            SelectObject(mem, line.into());
            let _ = Polyline(mem, &pts);
            SelectObject(mem, grid.into());
            let _ = DeleteObject(line.into());
        }
        SelectObject(mem, old_pen);
        let _ = DeleteObject(grid.into());

        // Labels.
        SetBkMode(mem, TRANSPARENT);
        SetTextColor(mem, TEXT);
        let now = points.last().copied().unwrap_or(0.0);
        let span = inner.activity.summary.try_borrow().map(|s| s.sample_secs).unwrap_or(2).max(1)
            * GRAPH_POINTS as u64;
        let span = if span >= 120 { format!("{} min", span / 60) } else { format!("{span} s") };
        let scope = inner.activity.summary.try_borrow().map(|s| s.scope).unwrap_or("");
        let scope = if scope.is_empty() { "all drives" } else { scope };
        let mut title = wide(&format!(
            "Writes to {scope}, all processes, last {span} — now {}",
            rate_text(now)
        ));
        let mut r = RECT { left: pad, top: 0, right: w - pad, bottom: top };
        let n = title.len() - 1;
        DrawTextW(mem, &mut title[..n], &mut r, DT_LEFT | DT_SINGLELINE | DT_VCENTER);
        let mut scale_label = wide(&rate_text(max));
        let n = scale_label.len() - 1;
        DrawTextW(mem, &mut scale_label[..n], &mut r, DT_RIGHT | DT_SINGLELINE | DT_VCENTER);

        let _ = BitBlt(dc, 0, 0, w, h, Some(mem), 0, 0, SRCCOPY);
        SelectObject(mem, old_font);
        SelectObject(mem, old_bmp);
        let _ = DeleteObject(bmp.into());
        let _ = DeleteDC(mem);
        let _ = EndPaint(hwnd, &ps);
    }
}

extern "system" fn wndproc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    // SAFETY: GWLP_USERDATA holds the shared state set in `create`, or 0.
    unsafe {
        match msg {
            WM_ERASEBKGND => LRESULT(1),
            WM_SETFONT => {
                FONT.with(|f| f.set(HFONT(wp.0 as *mut _)));
                LRESULT(0)
            }
            WM_PAINT => {
                match inner_of(hwnd) {
                    Some(inner) => paint(hwnd, inner),
                    None => return DefWindowProcW(hwnd, msg, wp, lp),
                }
                LRESULT(0)
            }
            _ => DefWindowProcW(hwnd, msg, wp, lp),
        }
    }
}
