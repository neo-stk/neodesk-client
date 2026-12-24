use super::{
    driver::{install_windows_driver, uninstall_driver},
    port::{check_add_local_port, check_delete_local_port},
    printer::{add_printer, delete_printer},
};
use hbb_common::{allow_err, lazy_static, log, ResultType};
use std::sync::Mutex;
use windows_strings::PCWSTR;

lazy_static::lazy_static!(
    static ref SETUP_MTX: Mutex<()> = Mutex::new(());
);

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
    allow_err!(delete_printer(&name));
    allow_err!(uninstall_driver(&PCWSTR::from_raw(old_driver.as_ptr())));
    allow_err!(check_delete_local_port(&name));
}
