//! Puts the manifest (Common Controls v6, per-monitor DPI awareness) and the
//! application icon into the executable.

#[path = "src/logo.rs"]
mod logo;

use std::path::PathBuf;

const RT_ICON: u16 = 3;
const RT_GROUP_ICON: u16 = 14;
const RT_MANIFEST: u16 = 24;
const LANG_EN_US: u16 = 0x0409;
/// The sizes Explorer and the taskbar ask for at 100% to 250% scaling.
const SIZES: [usize; 8] = [16, 20, 24, 32, 40, 48, 64, 256];

/// One entry of a compiled resource (`.res`) file.
fn entry(out: &mut Vec<u8>, kind: u16, id: u16, flags: u16, lang: u16, data: &[u8]) {
    out.extend((data.len() as u32).to_le_bytes());
    out.extend(32u32.to_le_bytes()); // header size
    out.extend([0xFF, 0xFF]);
    out.extend(kind.to_le_bytes());
    out.extend([0xFF, 0xFF]);
    out.extend(id.to_le_bytes());
    out.extend(0u32.to_le_bytes()); // data version
    out.extend(flags.to_le_bytes());
    out.extend(lang.to_le_bytes());
    out.extend(0u32.to_le_bytes()); // version
    out.extend(0u32.to_le_bytes()); // characteristics
    out.extend(data);
    while out.len() % 4 != 0 {
        out.push(0);
    }
}

/// An icon image as a device-independent bitmap: header, 32-bit pixels
/// bottom-up, then an (empty) 1-bit mask.
fn icon_image(size: usize) -> Vec<u8> {
    let pixels = logo::render(size);
    let mask_row = size.div_ceil(32) * 4;
    let mut out = Vec::with_capacity(40 + size * size * 4 + size * mask_row);
    out.extend(40u32.to_le_bytes());
    out.extend((size as i32).to_le_bytes());
    out.extend((size as i32 * 2).to_le_bytes()); // image and mask
    out.extend(1u16.to_le_bytes());
    out.extend(32u16.to_le_bytes());
    out.extend(0u32.to_le_bytes()); // uncompressed
    out.extend(((size * size * 4) as u32).to_le_bytes());
    out.extend([0u8; 16]);
    for y in (0..size).rev() {
        for x in 0..size {
            let p = &pixels[(y * size + x) * 4..][..4];
            // The renderer premultiplies; icon files do not.
            let a = p[3] as u32;
            let straight = |c: u8| if a == 0 { 0 } else { ((c as u32 * 255 + a / 2) / a).min(255) as u8 };
            out.extend([straight(p[0]), straight(p[1]), straight(p[2]), p[3]]);
        }
    }
    out.resize(out.len() + size * mask_row, 0);
    out
}

fn resources(manifest: &str) -> Vec<u8> {
    let mut out = Vec::new();
    entry(&mut out, 0, 0, 0, 0, &[]); // every .res file starts with an empty entry
    let mut group = Vec::new();
    group.extend(0u16.to_le_bytes());
    group.extend(1u16.to_le_bytes()); // icons
    group.extend((SIZES.len() as u16).to_le_bytes());
    for (i, &size) in SIZES.iter().enumerate() {
        let image = icon_image(size);
        let edge = if size >= 256 { 0 } else { size as u8 };
        group.extend([edge, edge, 0, 0]);
        group.extend(1u16.to_le_bytes()); // planes
        group.extend(32u16.to_le_bytes()); // bits per pixel
        group.extend((image.len() as u32).to_le_bytes());
        group.extend((i as u16 + 1).to_le_bytes());
        entry(&mut out, RT_ICON, i as u16 + 1, 0x1010, LANG_EN_US, &image);
    }
    entry(&mut out, RT_GROUP_ICON, 1, 0x1030, LANG_EN_US, &group);
    entry(&mut out, RT_MANIFEST, 1, 0x1030, LANG_EN_US, manifest.as_bytes());
    out
}

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed=src/logo.rs");
    println!("cargo:rerun-if-changed=../../ferrite.svg");
    if std::env::var_os("CARGO_CFG_WINDOWS").is_none() {
        return;
    }
    let manifest = embed_manifest::new_manifest("Ferrite");
    // The MSVC linker takes one compiled resource file, so the icon and the
    // manifest go in together. Other linkers get the manifest alone.
    if std::env::var("CARGO_CFG_TARGET_ENV").as_deref() == Ok("msvc") {
        let path = PathBuf::from(std::env::var_os("OUT_DIR").expect("OUT_DIR")).join("ferrite.res");
        std::fs::write(&path, resources(&manifest.to_string())).expect("unable to write the resource file");
        println!("cargo:rustc-link-arg-bins={}", path.display());
    } else {
        embed_manifest::embed_manifest(manifest).expect("unable to embed manifest");
    }
}
