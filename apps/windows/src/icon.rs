//! The app icon, rasterized at startup from the project's logo
//! (`ferrite.svg`): the mark in white on a rounded tile in the accent color,
//! so it stays visible on both light and dark taskbars.

use std::ptr::null_mut;

use windows_sys::Win32::Graphics::Gdi::{CreateBitmap, DeleteObject};
use windows_sys::Win32::UI::WindowsAndMessaging::{CreateIconIndirect, HICON, ICONINFO};

const LOGO_SVG: &str = include_str!("../../../ferrite.svg");
const ACCENT: [u8; 3] = [0xF0, 0x68, 0x3A];
/// Supersampling factor per axis.
const SS: usize = 4;

/// The `d` attribute of the first `<path>` and the view box size.
fn logo_path() -> (&'static str, f32) {
    let attr = |name: &str| {
        let start = LOGO_SVG.find(&format!("{name}=\""))? + name.len() + 2;
        Some(&LOGO_SVG[start..start + LOGO_SVG[start..].find('"')?])
    };
    let size = attr("viewBox").and_then(|v| v.split_whitespace().nth(2)?.parse().ok()).unwrap_or(32.0);
    (attr(" d").unwrap_or(""), size)
}

/// Flatten an SVG path (absolute M, L, H, V, C, Z) into closed polygons.
fn flatten(d: &str) -> Vec<Vec<(f32, f32)>> {
    let mut tokens = Vec::new();
    let mut number = String::new();
    for c in d.chars().chain(std::iter::once(' ')) {
        if c.is_ascii_digit() || c == '.' || (c == '-' && number.is_empty()) {
            number.push(c);
            continue;
        }
        if !number.is_empty() {
            tokens.push((None, number.parse::<f32>().unwrap_or(0.0)));
            number.clear();
        }
        if c == '-' {
            number.push(c);
        } else if c.is_ascii_alphabetic() {
            tokens.push((Some(c), 0.0));
        }
    }

    let mut polygons = Vec::new();
    let mut current: Vec<(f32, f32)> = Vec::new();
    let (mut x, mut y) = (0.0f32, 0.0f32);
    let mut command = 'M';
    let mut i = 0;
    let take = |i: &mut usize| {
        let v = tokens.get(*i).map_or(0.0, |t| t.1);
        *i += 1;
        v
    };
    while i < tokens.len() {
        if let (Some(c), _) = tokens[i] {
            command = c;
            i += 1;
            if c == 'Z' || c == 'z' {
                polygons.push(std::mem::take(&mut current));
            }
            continue;
        }
        match command {
            'M' => {
                if !current.is_empty() {
                    polygons.push(std::mem::take(&mut current));
                }
                (x, y) = (take(&mut i), take(&mut i));
                current.push((x, y));
                command = 'L';
            }
            'L' => {
                (x, y) = (take(&mut i), take(&mut i));
                current.push((x, y));
            }
            'H' => {
                x = take(&mut i);
                current.push((x, y));
            }
            'V' => {
                y = take(&mut i);
                current.push((x, y));
            }
            'C' => {
                let p: [f32; 6] = std::array::from_fn(|_| take(&mut i));
                for step in 1..=16 {
                    let t = step as f32 / 16.0;
                    let u = 1.0 - t;
                    let at = |a: f32, b: f32, c: f32, d: f32| u * u * u * a + 3.0 * u * u * t * b + 3.0 * u * t * t * c + t * t * t * d;
                    current.push((at(x, p[0], p[2], p[4]), at(y, p[1], p[3], p[5])));
                }
                (x, y) = (p[4], p[5]);
            }
            _ => i += 1, // unsupported command: skip its numbers
        }
    }
    if !current.is_empty() {
        polygons.push(current);
    }
    polygons
}

/// Even-odd point-in-polygon test over all subpaths.
fn inside(polygons: &[Vec<(f32, f32)>], px: f32, py: f32) -> bool {
    let mut hit = false;
    for poly in polygons {
        let mut j = poly.len().wrapping_sub(1);
        for i in 0..poly.len() {
            let ((xi, yi), (xj, yj)) = (poly[i], poly[j]);
            if (yi > py) != (yj > py) && px < (xj - xi) * (py - yi) / (yj - yi) + xi {
                hit = !hit;
            }
            j = i;
        }
    }
    hit
}

/// BGRA pixels (premultiplied) of the icon at `size` x `size`.
fn render(size: usize) -> Vec<u8> {
    let (d, view) = logo_path();
    let polygons = flatten(d);
    let n = size as f32;
    let radius = n * 0.22;
    // The mark occupies the middle 62% of the tile.
    let scale = view / (n * 0.62);
    let offset = n * 0.19;
    let mut out = vec![0u8; size * size * 4];
    for py in 0..size {
        for px in 0..size {
            let (mut tile, mut mark) = (0u32, 0u32);
            for sy in 0..SS {
                for sx in 0..SS {
                    let x = px as f32 + (sx as f32 + 0.5) / SS as f32;
                    let y = py as f32 + (sy as f32 + 0.5) / SS as f32;
                    // Rounded square: distance to the nearest corner circle.
                    let cx = x.clamp(radius, n - radius);
                    let cy = y.clamp(radius, n - radius);
                    if (x - cx).powi(2) + (y - cy).powi(2) <= radius * radius {
                        tile += 1;
                        if inside(&polygons, (x - offset) * scale, (y - offset) * scale) {
                            mark += 1;
                        }
                    }
                }
            }
            let total = (SS * SS) as f32;
            let (alpha, white) = (tile as f32 / total, mark as f32 / total);
            let o = (py * size + px) * 4;
            for c in 0..3 {
                // Tile color where there is no mark, white where there is.
                let v = ACCENT[2 - c] as f32 * (alpha - white) + 255.0 * white;
                out[o + c] = v.round() as u8;
            }
            out[o + 3] = (alpha * 255.0).round() as u8;
        }
    }
    out
}

pub fn app_icon(size: usize) -> HICON {
    let pixels = render(size);
    let mask = vec![0u8; size * size / 8 + size];
    unsafe {
        let color = CreateBitmap(size as i32, size as i32, 1, 32, pixels.as_ptr().cast());
        let mono = CreateBitmap(size as i32, size as i32, 1, 1, mask.as_ptr().cast());
        let info = ICONINFO { fIcon: 1, xHotspot: 0, yHotspot: 0, hbmMask: mono, hbmColor: color };
        let icon = CreateIconIndirect(&info);
        DeleteObject(color);
        DeleteObject(mono);
        if icon.is_null() { null_mut() } else { icon }
    }
}
