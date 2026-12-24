use super::{
    driver::{install_windows_driver, uninstall_driver},
    port::{check_add_local_port, check_delete_local_port},
    printer::{add_printer, check_spooler, delete_printer, is_driver_of_another},
};
use hbb_common::{allow_err, anyhow, lazy_static, log, ResultType};
use std::{io, sync::Mutex, time::Duration};
use winapi::shared::winerror::{ERROR_BUSY, ERROR_PRINTER_DRIVER_IN_USE};
use windows_strings::PCWSTR;

lazy_static::lazy_static!(
    static ref SETUP_MTX: Mutex<()> = Mutex::new(());
);

/// How often to try to remove what versions up to 1.6.1 left, a second apart.
const OLD_PARTS_ATTEMPTS: u32 = 10;

// Note: This function must be called in a separate thread.
// Because many functions in this module are blocking or synchronous.
// Calling this function from a thread that manages interaction with the user interface could make the application appear to be unresponsive.
/// Sets the printer up anew: one that is there already may be of a version
/// with a driver of its own.
pub fn install_update_printer(app_name: &str) -> ResultType<()> {
    uninstall_printer(app_name);
    let (name, port) = (crate::wide(&crate::printer_name(app_name)), crate::wide(crate::PORT));
    let _lock = SETUP_MTX.lock().unwrap();
    let port = PCWSTR::from_raw(port.as_ptr());
    check_add_local_port(&port)?;
    let name = PCWSTR::from_raw(name.as_ptr());
    let mut result = Ok(());
    for driver in crate::DRIVERS {
        let wide = crate::wide(driver);
        let wide = PCWSTR::from_raw(wide.as_ptr());
        result = install_windows_driver(&wide).and_then(|_| add_printer(&name, &wide, &port));
        match &result {
            Ok(()) => break,
            Err(err) => log::warn!("No printer with {driver}: {err}"),
        }
    }
    result
}

/// Removes the printer, and the driver and port of versions up to 1.6.1. The
/// driver of Windows and the port `nul:` stay: others may use them.
pub fn uninstall_printer(app_name: &str) {
    let (name, old_driver) = (crate::wide(&crate::printer_name(app_name)), crate::wide(crate::OLD_DRIVER));
    let name = PCWSTR::from_raw(name.as_ptr());
    let _lock = SETUP_MTX.lock().unwrap();
    if let Err(err) = check_spooler() {
        // Stopped or switched off: every step would wait for it in vain
        log::warn!("The printer can't be removed, Windows' print spooler doesn't answer: {err}");
        return;
    }
    allow_err!(delete_printer(&name));
    let old_driver = PCWSTR::from_raw(old_driver.as_ptr());
    // Desktop and the Companion had one driver together: it stays for the other
    let keep_driver = is_driver_of_another(&old_driver, &name).unwrap_or(false);
    // While something still has the printer open, such as a program that lists
    // printers, Windows keeps it, and with it the driver and the port
    for attempt in 1..=OLD_PARTS_ATTEMPTS {
        let driver = if keep_driver { Ok(()) } else { uninstall_driver(&old_driver) };
        let port = check_delete_local_port(&name);
        if driver.is_ok() && port.is_ok() {
            break;
        }
        let errors: Vec<_> = [driver, port].into_iter().filter_map(Result::err).collect();
        log::warn!("Old printer parts stay, attempt {attempt}: {errors:?}");
        if attempt == OLD_PARTS_ATTEMPTS || !errors.iter().any(is_in_use) {
            break;
        }
        std::thread::sleep(Duration::from_secs(1));
    }
}

/// Whether waiting can help.
fn is_in_use(err: &anyhow::Error) -> bool {
    let code = err.downcast_ref::<io::Error>().and_then(io::Error::raw_os_error).unwrap_or_default() as u32;
    [ERROR_BUSY, ERROR_PRINTER_DRIVER_IN_USE].contains(&code)
}
