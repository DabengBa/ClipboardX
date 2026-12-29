#![forbid(unsafe_code)]
#![cfg_attr(all(not(test), target_os = "windows"), windows_subsystem = "windows")]

//! Thin composition root for the ClipboardX GPUI desktop binary. Boot, CLI dispatch, smoke
//! verification, and window shell wiring live in `cbx-ui-shell::startup` / `cbx-ui-shell::smoke`.

use std::process::ExitCode;

fn main() -> ExitCode {
    cbx_platform::configure_process_allocator();
    cbx_ui_shell::startup::run_ui_binary(env!("CARGO_BIN_NAME"))
}

#[cfg(all(test, windows))]
#[test]
fn windows_desktop_entry_links_with_delayed_imports() {
    // Retain the production import graph in the test binary without starting the desktop.
    std::hint::black_box(main as fn() -> ExitCode);
}
