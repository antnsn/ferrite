//! The Ferrite mark as native images, drawn from the project's logo
//! (`ferrite.svg`): the app icon, which is the mark in white on a rounded
//! tile in the accent colour, and the menu-bar icon, which is the mark alone
//! for the system to tint.

use std::path::Path;
use std::ptr::null_mut;

use objc2::AllocAnyThread;
use objc2::rc::Retained;
use objc2_app_kit::{
    NSBezierPath, NSBitmapImageFileType, NSBitmapImageRep, NSColor, NSDeviceRGBColorSpace, NSGraphicsContext, NSImage,
};
use objc2_foundation::{NSDictionary, NSPoint, NSRect, NSSize};

use crate::native::ns;

const LOGO_SVG: &str = include_str!("../../../ferrite.svg");
const ACCENT: (f64, f64, f64) = (0xF0 as f64 / 255.0, 0x68 as f64 / 255.0, 0x3A as f64 / 255.0);
/// The sizes an `.iconset` holds, in pixels, with the names `iconutil` expects.
const ICONSET: [(&str, usize); 10] = [
    ("icon_16x16", 16),
    ("icon_16x16@2x", 32),
    ("icon_32x32", 32),
    ("icon_32x32@2x", 64),
    ("icon_128x128", 128),
    ("icon_128x128@2x", 256),
    ("icon_256x256", 256),
    ("icon_256x256@2x", 512),
    ("icon_512x512", 512),
    ("icon_512x512@2x", 1024),
];

/// The `d` attribute of the first `<path>` and the view box size.
fn logo_path() -> (&'static str, f64) {
    let attr = |name: &str| {
        let start = LOGO_SVG.find(&format!("{name}=\""))? + name.len() + 2;
        Some(&LOGO_SVG[start..start + LOGO_SVG[start..].find('"')?])
    };
    let size = attr("viewBox").and_then(|v| v.split_whitespace().nth(2)?.parse().ok()).unwrap_or(32.0);
    (attr(" d").unwrap_or(""), size)
}

/// The outline of the mark (absolute M, L, H, V, C, Z). `place` says where
/// a point of the view box goes in the image.
fn outline(place: impl Fn(f64, f64) -> NSPoint) -> Retained<NSBezierPath> {
    // Each command letter with the numbers that follow it.
    let mut commands: Vec<(char, Vec<f64>)> = Vec::new();
    let mut number = String::new();
    for c in logo_path().0.chars().chain(std::iter::once(' ')) {
        if c.is_ascii_digit() || c == '.' || (c == '-' && number.is_empty()) {
            number.push(c);
            continue;
        }
        if let (Some((_, numbers)), Ok(value)) = (commands.last_mut(), number.parse()) {
            numbers.push(value);
        }
        number.clear();
        if c == '-' {
            number.push(c);
        } else if c.is_ascii_alphabetic() {
            commands.push((c, Vec::new()));
        }
    }

    let path = NSBezierPath::bezierPath();
    let (mut x, mut y) = (0.0, 0.0);
    for (command, n) in commands {
        match command {
            'M' => {
                for (i, p) in n.chunks_exact(2).enumerate() {
                    (x, y) = (p[0], p[1]);
                    if i == 0 { path.moveToPoint(place(x, y)) } else { path.lineToPoint(place(x, y)) }
                }
            }
            'L' => {
                for p in n.chunks_exact(2) {
                    (x, y) = (p[0], p[1]);
                    path.lineToPoint(place(x, y));
                }
            }
            'H' => {
                for &v in &n {
                    x = v;
                    path.lineToPoint(place(x, y));
                }
            }
            'V' => {
                for &v in &n {
                    y = v;
                    path.lineToPoint(place(x, y));
                }
            }
            'C' => {
                for p in n.chunks_exact(6) {
                    path.curveToPoint_controlPoint1_controlPoint2(place(p[4], p[5]), place(p[0], p[1]), place(p[2], p[3]));
                    (x, y) = (p[4], p[5]);
                }
            }
            'Z' | 'z' => path.closePath(),
            _ => {} // not in the logo
        }
    }
    path
}

/// A transparent square bitmap `pixels` wide, drawn on by `draw`. AppKit
/// puts the origin at the bottom left.
fn bitmap(pixels: usize, draw: impl FnOnce(f64)) -> Option<Retained<NSBitmapImageRep>> {
    let rep = unsafe {
        NSBitmapImageRep::initWithBitmapDataPlanes_pixelsWide_pixelsHigh_bitsPerSample_samplesPerPixel_hasAlpha_isPlanar_colorSpaceName_bytesPerRow_bitsPerPixel(
            NSBitmapImageRep::alloc(),
            null_mut(),
            pixels as isize,
            pixels as isize,
            8,
            4,
            true,
            false,
            NSDeviceRGBColorSpace,
            0,
            0,
        )
    }?;
    let context = NSGraphicsContext::graphicsContextWithBitmapImageRep(&rep)?;
    NSGraphicsContext::saveGraphicsState_class();
    NSGraphicsContext::setCurrentContext(Some(&context));
    draw(pixels as f64);
    NSGraphicsContext::restoreGraphicsState_class();
    Some(rep)
}

/// The app icon in the shape macOS icons have: a rounded square that leaves
/// a margin of about a tenth around it.
fn draw_app_icon(n: f64) {
    let margin = n * 100.0 / 1024.0;
    let tile = n - 2.0 * margin;
    let radius = tile * 0.225;
    NSColor::colorWithSRGBRed_green_blue_alpha(ACCENT.0, ACCENT.1, ACCENT.2, 1.0).setFill();
    let square = NSRect::new(NSPoint::new(margin, margin), NSSize::new(tile, tile));
    NSBezierPath::bezierPathWithRoundedRect_xRadius_yRadius(square, radius, radius).fill();
    // The mark occupies the middle 62% of the tile.
    let scale = tile * 0.62 / logo_path().1;
    let offset = margin + tile * 0.19;
    NSColor::whiteColor().setFill();
    outline(|x, y| NSPoint::new(offset + x * scale, n - offset - y * scale)).fill();
}

fn image(points: f64, rep: &NSBitmapImageRep) -> Retained<NSImage> {
    let size = NSSize::new(points, points);
    rep.setSize(size);
    let image = NSImage::initWithSize(NSImage::alloc(), size);
    image.addRepresentation(rep);
    image
}

/// The app icon, for the Dock when Ferrite does not run from a bundle that
/// brings its own.
pub fn app_icon() -> Option<Retained<NSImage>> {
    Some(image(128.0, &*bitmap(256, draw_app_icon)?))
}

/// The mark as a template image, which the menu bar draws in its own colour.
pub fn menu_bar_icon() -> Option<Retained<NSImage>> {
    const POINTS: f64 = 18.0;
    let rep = bitmap(2 * POINTS as usize, |n| {
        // The mark is 24 units tall and centred on (16.5, 16) in its view
        // box; here it stands 14 points tall in the middle of the image.
        let scale = n / POINTS * 14.0 / 24.0;
        NSColor::blackColor().setFill();
        outline(|x, y| NSPoint::new(n / 2.0 + (x - 16.5) * scale, n / 2.0 - (y - 16.0) * scale)).fill();
    })?;
    let image = image(POINTS, &rep);
    image.setTemplate(true);
    Some(image)
}

/// Write the app icon as an `.iconset` folder, which `iconutil` turns into
/// the `.icns` file of the app bundle. Used by `bundle.sh`.
pub fn write_iconset(dir: &Path) -> Result<(), String> {
    std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
    for (name, pixels) in ICONSET {
        let file = dir.join(format!("{name}.png"));
        let png = bitmap(pixels, draw_app_icon)
            .and_then(|rep| unsafe { rep.representationUsingType_properties(NSBitmapImageFileType::PNG, &NSDictionary::new()) });
        if !png.is_some_and(|png| png.writeToFile_atomically(&ns(&file.to_string_lossy()), true)) {
            return Err(format!("could not write {}", file.display()));
        }
    }
    Ok(())
}
