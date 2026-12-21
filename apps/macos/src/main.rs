//! Native macOS frontend (AppKit).

#[cfg(target_os = "macos")]
mod app;
#[cfg(target_os = "macos")]
mod icon;
#[cfg(target_os = "macos")]
mod install;
#[cfg(target_os = "macos")]
mod menu;
#[cfg(target_os = "macos")]
mod native;
#[cfg(target_os = "macos")]
mod window;

#[cfg(target_os = "macos")]
fn main() {
    app::run();
}

#[cfg(not(target_os = "macos"))]
fn main() {
    eprintln!("ferrite-macos only runs on macOS; use the frontend for your OS.");
}
