//! Packs the programs to install into the setup program, and gives it the
//! same icon and manifest as the app.

#[path = "../windows/src/logo.rs"]
mod logo;
#[path = "../windows/res.rs"]
mod res;

use std::path::PathBuf;

/// What an installed Ferrite consists of.
const FILES: [&str; 3] = ["ferrite.exe", "ferrite-daemon.exe", "ferrite-cli.exe"];

/// The payload before compression: a count, then for each file its name and
/// its contents, each preceded by its length.
fn pack(dir: &PathBuf) -> Vec<u8> {
    let mut out = (FILES.len() as u32).to_le_bytes().to_vec();
    for name in FILES {
        let path = dir.join(name);
        let data = std::fs::read(&path).unwrap_or_else(|e| panic!("FERRITE_SETUP_PAYLOAD: {}: {e}", path.display()));
        out.extend((name.len() as u32).to_le_bytes());
        out.extend(name.as_bytes());
        out.extend((data.len() as u64).to_le_bytes());
        out.extend(data);
        println!("cargo:rerun-if-changed={}", path.display());
    }
    out
}

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed=../windows/res.rs");
    println!("cargo:rerun-if-changed=../windows/src/logo.rs");
    println!("cargo:rerun-if-env-changed=FERRITE_SETUP_PAYLOAD");
    let out = PathBuf::from(std::env::var_os("OUT_DIR").expect("OUT_DIR"));
    let payload = match std::env::var_os("FERRITE_SETUP_PAYLOAD") {
        Some(dir) => miniz_oxide::deflate::compress_to_vec(&pack(&PathBuf::from(dir)), 6),
        None => Vec::new(),
    };
    std::fs::write(out.join("payload.bin"), payload).expect("unable to write the payload");

    if std::env::var_os("CARGO_CFG_WINDOWS").is_none() {
        return;
    }
    let manifest = embed_manifest::new_manifest("Ferrite.Setup");
    if std::env::var("CARGO_CFG_TARGET_ENV").as_deref() == Ok("msvc") {
        let path = out.join("setup.res");
        std::fs::write(&path, res::resources(&manifest.to_string())).expect("unable to write the resource file");
        println!("cargo:rustc-link-arg-bins={}", path.display());
    } else {
        embed_manifest::embed_manifest(manifest).expect("unable to embed manifest");
    }
}
