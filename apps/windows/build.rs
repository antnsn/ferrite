//! Puts the manifest (Common Controls v6, per-monitor DPI awareness) and the
//! application icon into the executable.

#[path = "src/logo.rs"]
mod logo;
#[path = "res.rs"]
mod res;

use std::path::PathBuf;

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
        std::fs::write(&path, res::resources(&manifest.to_string())).expect("unable to write the resource file");
        println!("cargo:rustc-link-arg-bins={}", path.display());
    } else {
        embed_manifest::embed_manifest(manifest).expect("unable to embed manifest");
    }
}
