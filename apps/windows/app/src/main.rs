//! tmuxedo for Windows: the tray icon, pairing and the dashboard (docs/design/windows.md §11, §20).
//! The dashboard (session cards, the + sheet), Settings, local toasts and confirm on this PC.
#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]

mod qr;

#[cfg(windows)]
mod controller;
#[cfg(windows)]
mod native;
#[cfg(windows)]
mod toast;

#[cfg(windows)]
fn main() {
    controller::run();
}

#[cfg(not(windows))]
fn main() {
    eprintln!("tmuxedo for Windows runs on Windows only.");
    std::process::exit(1);
}
