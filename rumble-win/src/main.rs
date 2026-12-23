//! Native Windows GUI for rumble.
//!
//! This is a Win32 GUI built on [`native-windows-gui`]. It is Windows-only; on
//! every other platform the crate compiles to a stub `main` so the workspace
//! still builds — `rumble-gpui` is the front-end for macOS and Linux. Run it on
//! Windows with `cargo run -p rumble-win`.
//!
//! Only the window lives here. Everything it drives — the session pipeline, the
//! device list, the persisted settings — is in `rumble-app`, which `rumble-gpui`
//! shares.
//!
//! [`native-windows-gui`]: https://docs.rs/native-windows-gui

// Hide the console window on Windows — this is a GUI app.
#![cfg_attr(windows, windows_subsystem = "windows")]

#[cfg(windows)]
mod app;

#[cfg(windows)]
fn main() {
    app::run();
}

#[cfg(not(windows))]
fn main() {
    eprintln!("rumble-win is a native Windows application and only runs on Windows.");
    eprintln!("On macOS and Linux, use rumble-gpui instead.");
}
