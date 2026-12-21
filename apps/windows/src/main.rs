//! Native Windows frontend (Win32 + Common Controls).
#![cfg_attr(windows, windows_subsystem = "windows")]

#[cfg(windows)]
mod app;
#[cfg(windows)]
mod icon;
#[cfg(windows)]
mod install;
#[cfg(windows)]
mod logo;
#[cfg(windows)]
mod native;

#[cfg(windows)]
fn main() {
    app::run();
}

#[cfg(not(windows))]
fn main() {
    eprintln!("ferrite-windows only runs on Windows; use the frontend for your OS.");
}
