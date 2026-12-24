#![allow(non_snake_case)]

use hbb_common::{bail, ResultType};
use std::{io, ptr::null_mut};
use winapi::{
    shared::{
        minwindef::{BOOL, DWORD, FALSE, LPBYTE, LPDWORD},
        ntdef::{LPCWSTR, LPWSTR},
        winerror::{ERROR_ACCESS_DENIED, ERROR_FILE_NOT_FOUND, ERROR_INSUFFICIENT_BUFFER, ERROR_PATH_NOT_FOUND, ERROR_SUCCESS},
    },
    um::{
        winbase::{lstrcmpiW, lstrlenW},
        winnt::KEY_READ,
        winreg::{RegCloseKey, RegOpenKeyExW, HKEY_LOCAL_MACHINE},
    },
};
use windows_strings::PCWSTR;

mod driver;
mod port;
pub(crate) mod printer;
pub(crate) mod setup;

/// Whether our printer is set up. From the registry: Windows lists it only
/// for accounts that may print on it at the moment (access.rs).
pub fn is_rd_printer_installed(app_name: &str) -> ResultType<bool> {
    let path = crate::wide(&format!(
        "SYSTEM\\CurrentControlSet\\Control\\Print\\Printers\\{}",
        crate::printer_name(app_name)
    ));
    let mut key = null_mut();
    let result = unsafe { RegOpenKeyExW(HKEY_LOCAL_MACHINE, path.as_ptr(), 0, KEY_READ, &mut key) } as u32;
    match result {
        ERROR_SUCCESS => {
            unsafe { RegCloseKey(key) };
            Ok(true)
        }
        ERROR_FILE_NOT_FOUND | ERROR_PATH_NOT_FOUND => Ok(false),
        // There, but not for everybody to read
        ERROR_ACCESS_DENIED => Ok(true),
        err => bail!("The printers in the registry can't be read: {}", io::Error::from_raw_os_error(err as _)),
    }
}

fn get_wstr_bytes(p: LPWSTR) -> Vec<u16> {
    let mut vec_bytes = vec![];
    unsafe {
        let len: isize = lstrlenW(p) as _;
        if len > 0 {
            for i in 0..len + 1 {
                vec_bytes.push(*p.offset(i));
            }
        }
    }
    vec_bytes
}

fn is_name_equal(name: &PCWSTR, name_from_api: LPCWSTR) -> bool {
    // https://learn.microsoft.com/en-us/windows/win32/api/winbase/nf-winbase-lstrcmpiw
    // For some locales, the lstrcmpi function may be insufficient.
    // If this occurs, use `CompareStringEx` to ensure proper comparison.
    // For example, in Japan call with the NORM_IGNORECASE, NORM_IGNOREKANATYPE, and NORM_IGNOREWIDTH values to achieve the most appropriate non-exact string comparison.
    // Note that specifying these values slows performance, so use them only when necessary.
    //
    //  No need to consider `CompareStringEx` for now.
    unsafe { lstrcmpiW(name.as_ptr(), name_from_api) == 0 }
}

pub(crate) fn common_enum<T, R: Sized>(
    enum_name: &str,
    enum_fn: impl Fn(DWORD, LPBYTE, DWORD, LPDWORD, LPDWORD) -> BOOL,
    level: DWORD,
    mut on_data: impl FnMut(&T) -> Option<R>,
    on_no_data: impl Fn() -> Option<R>,
) -> ResultType<Option<R>> {
    let mut needed = 0;
    let mut returned = 0;
    enum_fn(level, null_mut(), 0, &mut needed, &mut returned);
    if needed == 0 {
        return Ok(on_no_data());
    }

    let mut buffer;
    let mut attempts = 0;
    loop {
        buffer = vec![0u8; needed as usize];
        let size = needed;
        if FALSE != enum_fn(level, buffer.as_mut_ptr(), size, &mut needed, &mut returned) {
            break;
        }
        // The list can grow between the two calls
        let err = io::Error::last_os_error();
        attempts += 1;
        if err.raw_os_error() != Some(ERROR_INSUFFICIENT_BUFFER as _) || attempts == 5 {
            bail!("Failed to call {}, error: {}", enum_name, err)
        }
    }

    // to-do: how to free the buffers in *const T?

    let p_enum_info = buffer.as_ptr() as *const T;
    unsafe {
        for i in 0..returned {
            let enum_info = p_enum_info.offset(i as isize);
            let r = on_data(&*enum_info);
            if r.is_some() {
                return Ok(r);
            }
        }
    }

    Ok(on_no_data())
}
