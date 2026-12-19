//! Icon pixel helpers shared by build.rs (which builds the exe's .ico from
//! the artwork in res/) and the app (which sizes the tray icon).
//! Pixels are square RGBA images with straight (non-premultiplied) alpha.

/// Shrink an image from `from`×`from` to `to`×`to` pixels by area averaging
/// (with premultiplied alpha), so an exact halving is a clean 2×2 average.
pub fn resample(src: &[u8], from: u32, to: u32) -> Vec<u8> {
    let (from, to) = (from as usize, to as usize);
    let scale = from as f64 / to as f64;
    let mut out = Vec::with_capacity(to * to * 4);
    // Source pixels overlapping [a, b) and how much of each lies inside.
    let spans = |i: usize| {
        let (a, b) = (i as f64 * scale, (i + 1) as f64 * scale);
        (a.floor() as usize..(b.ceil() as usize).min(from))
            .map(move |s| (s, (b.min(s as f64 + 1.0) - a.max(s as f64)).max(0.0)))
    };
    for dy in 0..to {
        for dx in 0..to {
            let mut acc = [0f64; 4];
            for (sy, wy) in spans(dy) {
                for (sx, wx) in spans(dx) {
                    let o = (sy * from + sx) * 4;
                    let w = wx * wy;
                    let a = src[o + 3] as f64 * w;
                    for k in 0..3 {
                        acc[k] += src[o + k] as f64 * a;
                    }
                    acc[3] += a;
                }
            }
            let area = scale * scale;
            if acc[3] <= 0.0 {
                out.extend_from_slice(&[0, 0, 0, 0]);
            } else {
                out.extend_from_slice(&[
                    (acc[0] / acc[3]).round() as u8,
                    (acc[1] / acc[3]).round() as u8,
                    (acc[2] / acc[3]).round() as u8,
                    (acc[3] / area).round().min(255.0) as u8,
                ]);
            }
        }
    }
    out
}

/// A multi-size Windows .ico file (32-bit BMP images) from `(size, rgba)`
/// images, smallest first.
pub fn ico(images: &[(u32, Vec<u8>)]) -> Vec<u8> {
    let bmps: Vec<Vec<u8>> = images.iter().map(|(n, px)| bmp_image(px, *n)).collect();
    let mut out = Vec::new();
    out.extend_from_slice(&[0, 0, 1, 0]); // reserved, type = icon
    out.extend_from_slice(&(images.len() as u16).to_le_bytes());
    let mut offset = 6 + 16 * images.len() as u32;
    for ((n, _), img) in images.iter().zip(&bmps) {
        let dim = if *n >= 256 { 0 } else { *n as u8 };
        out.extend_from_slice(&[dim, dim, 0, 0]);
        out.extend_from_slice(&1u16.to_le_bytes()); // planes
        out.extend_from_slice(&32u16.to_le_bytes()); // bits per pixel
        out.extend_from_slice(&(img.len() as u32).to_le_bytes());
        out.extend_from_slice(&offset.to_le_bytes());
        offset += img.len() as u32;
    }
    for img in bmps {
        out.extend_from_slice(&img);
    }
    out
}

/// One icon image: BITMAPINFOHEADER, bottom-up BGRA pixels, empty AND mask.
fn bmp_image(rgba: &[u8], n: u32) -> Vec<u8> {
    let s = n as usize;
    let mask_row = s.div_ceil(32) * 4;
    let mut out = Vec::with_capacity(40 + s * s * 4 + mask_row * s);
    for v in [40u32, n, n * 2] {
        out.extend_from_slice(&v.to_le_bytes()); // size, width, height (XOR + AND)
    }
    out.extend_from_slice(&1u16.to_le_bytes()); // planes
    out.extend_from_slice(&32u16.to_le_bytes()); // bits per pixel
    out.extend_from_slice(&[0u8; 24]); // compression, sizes, resolution, colours
    for y in (0..s).rev() {
        for x in 0..s {
            let o = (y * s + x) * 4;
            out.extend_from_slice(&[rgba[o + 2], rgba[o + 1], rgba[o], rgba[o + 3]]);
        }
    }
    out.resize(out.len() + mask_row * s, 0);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn halving_averages_two_by_two() {
        // 2×2 → 1×1: two opaque pixels (red, blue) and two transparent ones.
        let src = [255, 0, 0, 255, 0, 0, 255, 255, 0, 0, 0, 0, 9, 9, 9, 0];
        assert_eq!(resample(&src, 2, 1), vec![128, 0, 128, 128]);
    }

    #[test]
    fn same_size_is_identity() {
        let src: Vec<u8> = (0..4 * 9).map(|i| (i * 7) as u8).map(|v| v | 1).collect();
        let mut opaque = src.clone();
        for p in opaque.chunks_mut(4) {
            p[3] = 255;
        }
        assert_eq!(resample(&opaque, 3, 3), opaque);
    }
}
