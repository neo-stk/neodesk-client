//! Who may print on our printer: the person signed in while a caller is
//! connected who can print, else nobody. Windows shows a printer only to
//! accounts with a right on it, so it is there when it works and nobody's
//! pages end up in a queue that nobody reads.

use hbb_common::{bail, ResultType};
use std::{io, ptr::null_mut};
use winapi::{
    shared::{minwindef::FALSE, sddl::ConvertStringSecurityDescriptorToSecurityDescriptorW},
    um::{
        winbase::LocalFree,
        winnt::{HANDLE, PSECURITY_DESCRIPTOR, WRITE_DAC},
        winspool::{ClosePrinter, SetPrinterW, PRINTER_ACCESS_ADMINISTER, PRINTER_INFO_3},
    },
};

/// The system has all rights. Administrators manage the printer and its
/// jobs. A job belongs to the person who printed it (CO).
const NOBODY: &str = "D:P(A;;0xF000C;;;SY)(A;OIIO;0xF0030;;;SY)(A;;0xF0004;;;BA)(A;OIIO;0xF0030;;;BA)(A;OIIO;0xF0030;;;CO)";

/// The rights as Windows writes them. 0x20008: print, and see the printer.
fn rights(person: Option<&str>) -> String {
    match person {
        Some(sid) => format!("{NOBODY}(A;;0x20008;;;{sid})"),
        None => NOBODY.to_owned(),
    }
}

/// The rights in the form Windows takes, freed when it goes away.
pub(crate) struct Rights(pub PSECURITY_DESCRIPTOR);

impl Rights {
    pub(crate) fn new(person: Option<&str>) -> ResultType<Self> {
        let mut descriptor: PSECURITY_DESCRIPTOR = null_mut();
        let text = crate::wide(&rights(person));
        if unsafe { ConvertStringSecurityDescriptorToSecurityDescriptorW(text.as_ptr(), 1, &mut descriptor, null_mut()) } == FALSE {
            bail!("the printer's rights: {}", io::Error::last_os_error());
        }
        Ok(Self(descriptor))
    }
}

impl Drop for Rights {
    fn drop(&mut self) {
        unsafe { LocalFree(self.0 as _) };
    }
}

/// Lets the account `person` (its SID) print, or nobody.
pub fn let_print(app_name: &str, person: Option<&str>) -> ResultType<()> {
    let rights = Rights::new(person)?;
    let printer = match crate::jobs::open(&crate::printer_name(app_name), PRINTER_ACCESS_ADMINISTER | WRITE_DAC) {
        Ok(printer) => printer,
        Err(err) => bail!("the printer can't be opened: {err}"),
    };
    let done = set_rights(printer, &rights);
    unsafe { ClosePrinter(printer) };
    done
}

pub(crate) fn set_rights(printer: HANDLE, rights: &Rights) -> ResultType<()> {
    let mut info = PRINTER_INFO_3 { pSecurityDescriptor: rights.0 };
    if unsafe { SetPrinterW(printer, 3, &mut info as *mut _ as _, 0) } == FALSE {
        bail!("the printer's rights can't be changed: {}", io::Error::last_os_error());
    }
    Ok(())
}
