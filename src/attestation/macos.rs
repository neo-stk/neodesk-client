//! macOS security-chip key in the Secure Enclave (#1465). The key is a P-256
//! key that the Enclave makes and never hands out, so a copied disk cannot
//! answer the server's challenge.
//!
//! The Enclave gives the key out only wrapped: a blob that works in this Mac's
//! Enclave alone. The service keeps that blob in a file only root can read, and
//! hands it back for every signature. No keychain is involved, as the one that
//! takes Enclave keys is closed to a launchd daemon.
//!
//! CryptoKit, which does this, is there for Swift only. So a small program in
//! the app's bundle talks to the Enclave (macos/enclave_key.swift).
//!
//! Until somebody has signed in after a start, macOS refuses the key. That is
//! an error here, so the caller reports nothing and tries again.
//!
//! Switched off: the caller opens this only with the option
//! `allow-sep-attestation` set to `Y`. Until then nothing here runs.

use super::{kept_by_root, mac_without_enclave, ChipError, ChipKey};
use hbb_common::{
    base64::{engine::general_purpose::STANDARD, Engine as _},
    libc,
};
use std::{
    io::{Read, Write},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    time::{Duration, Instant},
};

/// The program next to the service that talks to the Enclave.
const HELPER: &str = "enclave-key";
/// How long it may take.
const HELPER_LIMIT: Duration = Duration::from_secs(30);
/// An uncompressed P-256 point: 0x04 || X || Y.
const POINT_LEN: usize = 65;
/// r || s
const SIGNATURE_LEN: usize = 64;

/// The device's chip key in the Secure Enclave.
pub struct SepChip {
    helper: PathBuf,
    wrapped: Vec<u8>,
    public_sec1: Vec<u8>,
}

impl SepChip {
    /// Opens the device's chip key, creating it the first time. `None` means
    /// this Mac surely has no Secure Enclave. An error means the Enclave can't
    /// be used right now, so the caller reports nothing and tries again.
    pub fn open() -> Result<Option<Self>, ChipError> {
        if model().map_or(false, |model| mac_without_enclave(&model)) {
            return Ok(None);
        }
        let helper = std::env::current_exe()
            .map_err(|e| ChipError::Unavailable(format!("find {HELPER}: {e}")))?
            .with_file_name(HELPER);
        Self::load(
            helper,
            &crate::platform::macos::attest_key_path(),
            crate::platform::macos::is_private_to_root,
        )
        .map(Some)
    }

    fn load(
        helper: PathBuf,
        file: &Path,
        trusted: impl Fn(&Path) -> bool,
    ) -> Result<Self, ChipError> {
        // Only a missing file leads to a new key. A key that can't be used for
        // now stays, so the device doesn't lose it to a passing failure.
        let wrapped = kept_by_root(file, trusted, || {
            let mut answer = ask(&helper, "create", &[])?;
            if answer.len() != 2 || answer[0].is_empty() {
                return Err("create: unexpected answer".to_owned());
            }
            Ok(answer.swap_remove(0))
        })
        .map_err(ChipError::Unavailable)?;
        let public_sec1 = ask_one(&helper, "public", &[&wrapped])
            .and_then(|point| match point.first() {
                Some(4) if point.len() == POINT_LEN => Ok(point),
                _ => Err("public: unexpected answer".to_owned()),
            })
            .map_err(ChipError::Unavailable)?;
        Ok(Self {
            helper,
            wrapped,
            public_sec1,
        })
    }
}

impl ChipKey for SepChip {
    fn public_sec1(&self) -> Vec<u8> {
        self.public_sec1.clone()
    }

    fn sign(&self, message: &[u8]) -> Result<Vec<u8>, ChipError> {
        let signature =
            ask_one(&self.helper, "sign", &[&self.wrapped, message]).map_err(ChipError::Sign)?;
        if signature.len() != SIGNATURE_LEN {
            return Err(ChipError::Sign("sign: unexpected answer".into()));
        }
        Ok(signature)
    }

    fn kind(&self) -> &'static str {
        "sep"
    }
}

fn ask_one(helper: &Path, command: &str, input: &[&[u8]]) -> Result<Vec<u8>, String> {
    let mut answer = ask(helper, command, input)?;
    if answer.len() != 1 {
        return Err(format!("{command}: unexpected answer"));
    }
    Ok(answer.remove(0))
}

/// Runs the helper and returns the lines of its answer. The wrapped key goes
/// over the standard input, as anybody can read a command line.
fn ask(helper: &Path, command: &str, input: &[&[u8]]) -> Result<Vec<Vec<u8>>, String> {
    let failed = |what: &str| format!("{HELPER} {command}: {what}");
    let mut child = Command::new(helper)
        .arg(command)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| failed(&e.to_string()))?;
    let lines: String = input
        .iter()
        .map(|part| STANDARD.encode(part) + "\n")
        .collect();
    // A helper that ended early closed its input: what it said is below.
    if let Some(mut stdin) = child.stdin.take() {
        let _ = stdin.write_all(lines.as_bytes());
    }
    // What goes in and comes out fits into the pipes, so neither side waits
    // for the other.
    let started = Instant::now();
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) if started.elapsed() < HELPER_LIMIT => {
                std::thread::sleep(Duration::from_millis(20))
            }
            other => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(failed(
                    &other
                        .err()
                        .map_or("took too long".into(), |e| e.to_string()),
                ));
            }
        }
    };
    let (mut out, mut err) = (String::new(), String::new());
    if let Some(mut stdout) = child.stdout.take() {
        stdout
            .read_to_string(&mut out)
            .map_err(|e| failed(&e.to_string()))?;
    }
    if let Some(mut stderr) = child.stderr.take() {
        let _ = stderr.read_to_string(&mut err);
    }
    if !status.success() {
        return Err(failed(&format!("{status}, {}", err.trim())));
    }
    out.lines()
        .map(|line| STANDARD.decode(line).map_err(|e| failed(&e.to_string())))
        .collect()
}

/// The Mac's model identifier, such as "MacBookPro18,3".
fn model() -> Option<String> {
    let mut text = [0u8; 64];
    let mut len = text.len();
    let failed = unsafe {
        libc::sysctlbyname(
            b"hw.model\0".as_ptr() as *const libc::c_char,
            text.as_mut_ptr() as *mut libc::c_void,
            &mut len,
            std::ptr::null_mut(),
            0,
        )
    } != 0;
    if failed {
        return None;
    }
    let text = text.get(..len)?;
    let end = text.iter().position(|b| *b == 0).unwrap_or(len);
    String::from_utf8(text[..end].to_vec()).ok()
}
