//! The printer people on a remote Windows computer print to for the caller.
//! It uses a driver that comes with Windows and no file of ours.
#![cfg(target_os = "windows")]

pub mod access;
pub mod jobs;
mod setup;
pub use setup::{
    is_rd_printer_installed,
    setup::{install_update_printer, uninstall_printer},
};

/// Writes a job as XPS, which the caller's app prints. Windows brings it
/// along since Windows 8, on x64 and arm64.
const DRIVER: &str = "Microsoft XPS Class Driver";
/// Takes the pages and forgets them; the queue keeps them (jobs.rs).
const PORT: &str = "nul:";
/// The driver of versions up to 1.6.1, which an install and an uninstall
/// remove. Its port had the printer's name.
const OLD_DRIVER: &str = "RustDesk v4 Printer Driver";

fn printer_name(app_name: &str) -> String {
    format!("{app_name} Printer")
}

fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain(Some(0)).collect()
}
