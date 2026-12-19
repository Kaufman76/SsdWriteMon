//! The app icon, from the artwork in res/ (one hand-tuned PNG per size,
//! decoded by build.rs). The tray shows it in greyscale while alerts are
//! paused, and with a red dot while an app is over the limit.

use crate::iconfile;

// `ART: &[(u32, &[u8])]`: RGBA pixels of each artwork size, smallest first.
include!(concat!(env!("OUT_DIR"), "/icon_art.rs"));

/// The exe's icon file (all sizes), as built by build.rs.
pub const ICO: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/app.ico"));

#[derive(Clone, Copy, PartialEq)]
pub enum State {
    Normal,
    Paused,
    Alert,
}

/// The icon as `size`×`size` RGBA pixels: the artwork drawn for that size,
/// or else the next larger one scaled down.
pub fn rgba(state: State, size: u32) -> Vec<u8> {
    let largest = ART[ART.len() - 1].0;
    let size = size.clamp(1, largest);
    let &(n, art) = ART.iter().find(|(n, _)| *n >= size).expect("ART is not empty");
    let mut px = if n == size { art.to_vec() } else { iconfile::resample(art, n, size) };
    match state {
        State::Normal => {}
        State::Paused => greyscale(&mut px),
        State::Alert => red_dot(&mut px, size),
    }
    px
}

fn greyscale(px: &mut [u8]) {
    for p in px.chunks_mut(4) {
        let l = (0.299 * p[0] as f32 + 0.587 * p[1] as f32 + 0.114 * p[2] as f32).round() as u8;
        p[..3].fill(l);
    }
}

/// A red dot with a white ring in the top-right corner.
fn red_dot(px: &mut [u8], size: u32) {
    const RED: [f32; 3] = [232.0, 17.0, 35.0];
    const WHITE: [f32; 3] = [255.0; 3];
    const N: u32 = 4; // samples per pixel, per axis
    let s = size as f32;
    // In the corner, clear of the label; at least 7 px across.
    let r = (s * 0.17).max(3.5);
    let (cx, cy) = (s - r, r);
    let inner = r - (s / 16.0).max(1.0);
    for y in 0..size {
        for x in 0..size {
            let (mut red, mut disc) = (0u32, 0u32);
            for sy in 0..N {
                for sx in 0..N {
                    let fx = x as f32 + (sx as f32 + 0.5) / N as f32;
                    let fy = y as f32 + (sy as f32 + 0.5) / N as f32;
                    let d = ((fx - cx).powi(2) + (fy - cy).powi(2)).sqrt();
                    if d <= r {
                        disc += 1;
                        if d <= inner {
                            red += 1;
                        }
                    }
                }
            }
            let o = ((y * size + x) * 4) as usize;
            let p = &mut px[o..o + 4];
            over(p, WHITE, disc as f32 / (N * N) as f32);
            over(p, RED, red as f32 / (N * N) as f32);
        }
    }
}

/// Paint `rgb` with coverage `a` over a straight-alpha pixel.
fn over(p: &mut [u8], rgb: [f32; 3], a: f32) {
    if a <= 0.0 {
        return;
    }
    let pa = p[3] as f32 / 255.0;
    let oa = a + pa * (1.0 - a);
    for k in 0..3 {
        p[k] = ((rgb[k] * a + p[k] as f32 * pa * (1.0 - a)) / oa).round() as u8;
    }
    p[3] = (oa * 255.0).round() as u8;
}
