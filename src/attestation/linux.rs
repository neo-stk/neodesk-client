//! Linux security-chip key on a TPM 2.0 (#1465), over the kernel's TPM
//! resource manager with raw TPM2 commands, so no package needs the tss2
//! libraries.
//!
//! The key is a P-256 signing key that the TPM derives from its owner seed
//! and a template (TPM2_CreatePrimary). The same template gives the same key at
//! every start, so the TPM stores nothing. Clearing the TPM replaces the seed
//! and with it the key. The private key never leaves the TPM: a copied disk
//! can't answer the server's challenge.
//!
//! On many systems the group tss may open the device node as well. So the key
//! also needs a random secret that the service keeps in a file only root can
//! read. The secret gives the key its password, and it goes into the template.
//! The password alone would not do: the TPM leaves it out when it derives the
//! key, so anybody could have the same key made with a password of their own.

use super::{kept_by_root, ChipError, ChipKey};
use sha2::{Digest, Sha256};
use std::fs::{File, OpenOptions};
use std::io::{ErrorKind, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

/// The kernel's TPM resource manager. It keeps the keys of every opener apart
/// and drops ours when the file is closed.
const DEVICE: &str = "/dev/tpmrm0";
/// The length of the service's secret.
const SECRET_LEN: usize = 32;
/// What the secret is hashed with for each of its two uses.
const TEMPLATE_LABEL: &[u8] = b"sk.neode.attest.p256 template";
const PASSWORD_LABEL: &[u8] = b"sk.neode.attest.p256 password";
/// P-256 coordinates and signature halves are 32 bytes each.
const COORD_LEN: usize = 32;
/// The size of a command's and an answer's header: tag, size, code.
const HEADER_LEN: usize = 10;
/// The largest answer the kernel hands out (TPM_BUFSIZE).
const MAX_ANSWER: usize = 4096;

// The TPM 2.0 constants, by their names in part 2 of the specification.
const TPM_ST_SESSIONS: u16 = 0x8002;
const TPM_ST_HASHCHECK: u16 = 0x8024;
const TPM_CC_CREATE_PRIMARY: u32 = 0x0000_0131;
const TPM_CC_SIGN: u32 = 0x0000_015D;
const TPM_RC_SUCCESS: u32 = 0;
const TPM_RH_OWNER: u32 = 0x4000_0001;
const TPM_RH_NULL: u32 = 0x4000_0007;
const TPM_RS_PW: u32 = 0x4000_0009;
const TPM_ALG_SHA256: u16 = 0x000B;
const TPM_ALG_NULL: u16 = 0x0010;
const TPM_ALG_ECDSA: u16 = 0x0018;
const TPM_ALG_ECC: u16 = 0x0023;
const TPM_ECC_NIST_P256: u16 = 0x0003;
/// fixedTPM, fixedParent, sensitiveDataOrigin, userWithAuth, noDA and sign:
/// made in this TPM, never leaves it, signs, and a wrong password elsewhere
/// can't lock it.
const KEY_ATTRIBUTES: u32 = 1 << 1 | 1 << 4 | 1 << 5 | 1 << 6 | 1 << 10 | 1 << 18;

/// The device's chip key, loaded in the TPM as long as this is held.
pub struct TpmChip<T = File> {
    tpm: Mutex<T>,
    handle: u32,
    password: [u8; 32],
    public_sec1: Vec<u8>,
}

impl TpmChip {
    /// Opens the device's chip key. `None` means this computer surely has no
    /// TPM 2.0: the kernel has no device node for one. An error means there
    /// may be one that can't be used right now (busy, no access, locked by an
    /// owner password), so the caller reports nothing and tries again.
    pub fn open() -> Result<Option<Self>, ChipError> {
        Self::open_at(
            DEVICE,
            &secret_path(),
            // Some systems have a link at /root
            |path| {
                path.canonicalize().map_or(false, |path| {
                    crate::platform::managed_file::is_private_to_root(&path)
                })
            },
        )
    }

    fn open_at(
        path: &str,
        secret: &Path,
        trusted: impl Fn(&Path) -> bool,
    ) -> Result<Option<Self>, ChipError> {
        match OpenOptions::new().read(true).write(true).open(path) {
            Ok(device) => {
                let secret = read_secret(secret, trusted).map_err(ChipError::Unavailable)?;
                Self::load(device, &secret).map(Some)
            }
            Err(e)
                if e.kind() == ErrorKind::NotFound
                    || e.raw_os_error() == Some(hbb_common::libc::ENODEV) =>
            {
                Ok(None)
            }
            Err(e) => Err(ChipError::Unavailable(format!("open {path}: {e}"))),
        }
    }
}

impl<T: Read + Write> TpmChip<T> {
    /// Has the TPM derive the key of `secret` and keeps its handle and public
    /// point.
    fn load(mut tpm: T, secret: &[u8; SECRET_LEN]) -> Result<Self, ChipError> {
        let password = password(secret);
        let answer = run(&mut tpm, &create_primary_command(secret, &password))
            .map_err(|m| ChipError::Unavailable(format!("create TPM key: {m}")))?;
        let (handle, public_sec1) = read_created_key(&answer)
            .ok_or_else(|| ChipError::Unavailable("create TPM key: unexpected answer".into()))?;
        Ok(Self {
            tpm: Mutex::new(tpm),
            handle,
            password,
            public_sec1,
        })
    }
}

impl<T: Read + Write + Send> ChipKey for TpmChip<T> {
    fn public_sec1(&self) -> Vec<u8> {
        self.public_sec1.clone()
    }

    fn sign(&self, message: &[u8]) -> Result<Vec<u8>, ChipError> {
        let command = sign_command(self.handle, &self.password, &Sha256::digest(message));
        let mut tpm = self
            .tpm
            .lock()
            .map_err(|_| ChipError::Sign("TPM lock poisoned".into()))?;
        let answer = run(&mut *tpm, &command).map_err(ChipError::Sign)?;
        read_signature(&answer).ok_or_else(|| ChipError::Sign("unexpected answer".into()))
    }

    fn kind(&self) -> &'static str {
        "tpm"
    }
}

/// The file with the service's secret, in the folder of its config, where the
/// device's own key is as well.
fn secret_path() -> PathBuf {
    let app = hbb_common::config::APP_NAME.read().unwrap().clone();
    hbb_common::config::Config::path(format!("{app}_attest_secret"))
}

/// The service's secret. The first call makes it.
fn read_secret(path: &Path, trusted: impl Fn(&Path) -> bool) -> Result<[u8; SECRET_LEN], String> {
    use hbb_common::sodiumoxide::randombytes::randombytes;
    kept_by_root(path, trusted, || Ok(randombytes(SECRET_LEN)))?
        .try_into()
        .map_err(|_| format!("{} has a wrong size", path.display()))
}

fn hash_secret(label: &[u8], secret: &[u8; SECRET_LEN]) -> [u8; 32] {
    Sha256::new()
        .chain_update(label)
        .chain_update(secret)
        .finalize()
        .into()
}

/// The key's password. A TPM cuts zeros off the end of one, so there are none.
fn password(secret: &[u8; SECRET_LEN]) -> [u8; 32] {
    let mut password = hash_secret(PASSWORD_LABEL, secret);
    password[31] |= 1;
    password
}

/// Sends one command and returns what follows the answer's header, or why
/// there is none.
fn run<T: Read + Write>(tpm: &mut T, command: &[u8]) -> Result<Vec<u8>, String> {
    // The kernel takes a command only as one whole write.
    tpm.write_all(command).map_err(|e| format!("write: {e}"))?;
    // It hands out the answer in one read; a socket may take several.
    let mut answer = vec![0u8; MAX_ANSWER];
    let mut have = 0;
    loop {
        let n = match tpm.read(&mut answer[have..]) {
            Ok(n) => n,
            Err(e) if e.kind() == ErrorKind::Interrupted => continue,
            Err(e) => return Err(format!("read: {e}")),
        };
        if n == 0 {
            return Err("the answer is cut off".into());
        }
        have += n;
        let mut header = Reader(&answer[..have]);
        let (Some(_tag), Some(size), Some(code)) = (header.u16(), header.u32(), header.u32())
        else {
            continue;
        };
        let size = size as usize;
        if !(HEADER_LEN..=MAX_ANSWER).contains(&size) || have > size {
            return Err("the answer has a wrong size".into());
        }
        if have < size {
            continue;
        }
        if code != TPM_RC_SUCCESS {
            return Err(format!("TPM error {code:#x}"));
        }
        return Ok(answer[HEADER_LEN..size].to_vec());
    }
}

/// A command on one handle, authorized with the handle's password.
fn command(code: u32, handle: u32, password: &[u8], parameters: &[u8]) -> Vec<u8> {
    // TPMS_AUTH_COMMAND: the password session, no nonce, no attributes, the
    // password.
    let mut auth = Vec::new();
    put_u32(&mut auth, TPM_RS_PW);
    put_sized(&mut auth, &[]);
    auth.push(0);
    put_sized(&mut auth, password);

    let mut body = Vec::new();
    put_u32(&mut body, handle);
    put_u32(&mut body, auth.len() as u32);
    body.extend_from_slice(&auth);
    body.extend_from_slice(parameters);

    let mut out = Vec::with_capacity(HEADER_LEN + body.len());
    put_u16(&mut out, TPM_ST_SESSIONS);
    put_u32(&mut out, (HEADER_LEN + body.len()) as u32);
    put_u32(&mut out, code);
    out.extend_from_slice(&body);
    out
}

/// TPM2_CreatePrimary of the P-256 signing key under the owner hierarchy.
/// Any change to this template gives every computer a new chip key.
fn create_primary_command(secret: &[u8; SECRET_LEN], password: &[u8]) -> Vec<u8> {
    // TPMT_PUBLIC
    let mut template = Vec::new();
    put_u16(&mut template, TPM_ALG_ECC);
    put_u16(&mut template, TPM_ALG_SHA256);
    put_u32(&mut template, KEY_ATTRIBUTES);
    put_sized(&mut template, &[]); // no policy
    put_u16(&mut template, TPM_ALG_NULL); // no symmetric cipher
    put_u16(&mut template, TPM_ALG_ECDSA);
    put_u16(&mut template, TPM_ALG_SHA256);
    put_u16(&mut template, TPM_ECC_NIST_P256);
    put_u16(&mut template, TPM_ALG_NULL); // no key derivation
    put_sized(&mut template, &hash_secret(TEMPLATE_LABEL, secret)); // unique, x
    put_sized(&mut template, &[0; COORD_LEN]); // unique, y

    // TPMS_SENSITIVE_CREATE: the key's password and no data of ours
    let mut sensitive = Vec::new();
    put_sized(&mut sensitive, password);
    put_sized(&mut sensitive, &[]);

    let mut parameters = Vec::new();
    put_sized(&mut parameters, &sensitive);
    put_sized(&mut parameters, &template);
    put_sized(&mut parameters, &[]); // outsideInfo
    put_u32(&mut parameters, 0); // creationPCR: none

    // The owner hierarchy itself has no password, unless an owner set one
    command(TPM_CC_CREATE_PRIMARY, TPM_RH_OWNER, &[], &parameters)
}

/// TPM2_Sign: ECDSA over a SHA-256 digest.
fn sign_command(handle: u32, password: &[u8], digest: &[u8]) -> Vec<u8> {
    let mut parameters = Vec::new();
    put_sized(&mut parameters, digest);
    put_u16(&mut parameters, TPM_ALG_ECDSA);
    put_u16(&mut parameters, TPM_ALG_SHA256);
    // TPMT_TK_HASHCHECK, the empty ticket: the digest was made outside the TPM
    put_u16(&mut parameters, TPM_ST_HASHCHECK);
    put_u32(&mut parameters, TPM_RH_NULL);
    put_sized(&mut parameters, &[]);
    command(TPM_CC_SIGN, handle, password, &parameters)
}

/// The handle and the uncompressed SEC1 point out of TPM2_CreatePrimary's
/// answer.
fn read_created_key(answer: &[u8]) -> Option<(u32, Vec<u8>)> {
    let mut answer = Reader(answer);
    let handle = answer.u32()?;
    let _parameter_size = answer.u32()?;
    let mut public = Reader(answer.sized()?);
    let is_ours = public.u16()? == TPM_ALG_ECC
        && public.u16()? == TPM_ALG_SHA256
        && public.u32()? == KEY_ATTRIBUTES
        && public.sized()?.is_empty()
        && public.u16()? == TPM_ALG_NULL
        && public.u16()? == TPM_ALG_ECDSA
        && public.u16()? == TPM_ALG_SHA256
        && public.u16()? == TPM_ECC_NIST_P256
        && public.u16()? == TPM_ALG_NULL;
    if !is_ours {
        return None;
    }
    let mut sec1 = vec![4];
    sec1.extend_from_slice(&coordinate(public.sized()?)?);
    sec1.extend_from_slice(&coordinate(public.sized()?)?);
    Some((handle, sec1))
}

/// The raw r||s out of TPM2_Sign's answer.
fn read_signature(answer: &[u8]) -> Option<Vec<u8>> {
    let mut answer = Reader(answer);
    let _parameter_size = answer.u32()?;
    if answer.u16()? != TPM_ALG_ECDSA || answer.u16()? != TPM_ALG_SHA256 {
        return None;
    }
    let mut raw = coordinate(answer.sized()?)?.to_vec();
    raw.extend_from_slice(&coordinate(answer.sized()?)?);
    Some(raw)
}

/// A number of the curve at its full length: some TPMs leave leading zeros
/// out.
fn coordinate(bytes: &[u8]) -> Option<[u8; COORD_LEN]> {
    let mut out = [0u8; COORD_LEN];
    out[COORD_LEN.checked_sub(bytes.len())?..].copy_from_slice(bytes);
    Some(out)
}

// The TPM writes its numbers big-endian and puts a 16-bit length before
// everything of variable size.

fn put_u16(out: &mut Vec<u8>, value: u16) {
    out.extend_from_slice(&value.to_be_bytes());
}

fn put_u32(out: &mut Vec<u8>, value: u32) {
    out.extend_from_slice(&value.to_be_bytes());
}

fn put_sized(out: &mut Vec<u8>, bytes: &[u8]) {
    put_u16(out, bytes.len() as u16);
    out.extend_from_slice(bytes);
}

struct Reader<'a>(&'a [u8]);

impl<'a> Reader<'a> {
    fn take(&mut self, len: usize) -> Option<&'a [u8]> {
        if len > self.0.len() {
            return None;
        }
        let (head, rest) = self.0.split_at(len);
        self.0 = rest;
        Some(head)
    }

    fn u16(&mut self) -> Option<u16> {
        Some(u16::from_be_bytes(self.take(2)?.try_into().ok()?))
    }

    fn u32(&mut self) -> Option<u32> {
        Some(u32::from_be_bytes(self.take(4)?.try_into().ok()?))
    }

    fn sized(&mut self) -> Option<&'a [u8]> {
        let len = self.u16()?;
        self.take(len as usize)
    }
}

#[cfg(test)]
mod tests {
    use super::super::tests::verify_sec1;
    use super::super::{answer_challenge, binding_message, build_binding, challenge_message};
    use super::*;
    use hbb_common::base64::{engine::general_purpose::STANDARD, Engine as _};
    use std::os::unix::net::UnixStream;
    use std::process::{Child, Command, Stdio};
    use std::time::{Duration, Instant};

    /// Names the swtpm program for the tests that need a software TPM, for
    /// example NEODESK_TEST_SWTPM=/usr/bin/swtpm. They skip without it.
    const SWTPM: &str = "NEODESK_TEST_SWTPM";

    const SECRET: [u8; SECRET_LEN] = [42; SECRET_LEN];

    /// A folder for a software TPM's state, removed at the end.
    struct Folder(PathBuf);

    impl Folder {
        fn new() -> Self {
            let path = std::env::temp_dir().join(format!("nd-swtpm-{}", uuid::Uuid::new_v4()));
            std::fs::create_dir(&path).unwrap();
            Self(path)
        }
    }

    impl Drop for Folder {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    /// A running software TPM. It speaks the same raw commands as the
    /// kernel's device, over a socket.
    struct SoftTpm {
        process: Child,
        socket: PathBuf,
    }

    impl SoftTpm {
        fn start(program: &str, state: &Path) -> Self {
            let socket = state.join("socket");
            let _ = std::fs::remove_file(&socket);
            let process = Command::new(program)
                .args(["socket", "--tpm2", "--tpmstate"])
                .arg(format!("dir={}", state.display()))
                .arg("--server")
                .arg(format!("type=unixio,path={}", socket.display()))
                .args(["--flags", "not-need-init,startup-clear"])
                .stdin(Stdio::null())
                .spawn()
                .unwrap();
            Self { process, socket }
        }

        fn chip(&self, secret: &[u8; SECRET_LEN]) -> TpmChip<UnixStream> {
            let start = Instant::now();
            let stream = loop {
                match UnixStream::connect(&self.socket) {
                    Ok(stream) => break stream,
                    Err(e) if start.elapsed() > Duration::from_secs(10) => panic!("swtpm: {e}"),
                    Err(_) => std::thread::sleep(Duration::from_millis(20)),
                }
            };
            stream
                .set_read_timeout(Some(Duration::from_secs(20)))
                .unwrap();
            TpmChip::load(stream, secret).unwrap()
        }
    }

    impl Drop for SoftTpm {
        fn drop(&mut self) {
            let _ = self.process.kill();
            let _ = self.process.wait();
        }
    }

    fn swtpm() -> Option<String> {
        let program = std::env::var(SWTPM).ok().filter(|p| !p.is_empty());
        if program.is_none() {
            eprintln!("skipped: set {SWTPM} to the swtpm program");
        }
        program
    }

    #[test]
    fn tpm_key_signs_what_the_server_checks() {
        let Some(program) = swtpm() else { return };
        let state = Folder::new();
        let tpm = SoftTpm::start(&program, &state.0);
        let chip = tpm.chip(&SECRET);
        let device_key = [7u8; 32];

        let binding = build_binding(&chip, "attest0device1", &device_key).unwrap();
        assert_eq!(binding.chip_kind, "tpm");
        assert_eq!(binding.chip_pub.len(), 65);
        let bound = binding_message(
            "attest0device1",
            &device_key,
            &binding.chip_pub,
            &binding.nonce,
        );
        assert!(verify_sec1(&binding.chip_pub, &bound, &binding.signature));

        // Enough answers that some r or s starts with a zero byte
        for i in 0..300 {
            let nonce = i.to_string();
            let answer = answer_challenge(&chip, "attest0device1", &device_key, &nonce).unwrap();
            let signature = STANDARD.decode(answer).unwrap();
            assert_eq!(signature.len(), 64);
            let message = challenge_message("attest0device1", &device_key, &nonce);
            assert!(verify_sec1(&binding.chip_pub, &message, &signature));
            assert!(!verify_sec1(&binding.chip_pub, b"another", &signature));
        }
    }

    #[test]
    fn tpm_key_survives_a_restart_and_differs_per_tpm() {
        let Some(program) = swtpm() else { return };
        let (state, other_state) = (Folder::new(), Folder::new());
        let before = SoftTpm::start(&program, &state.0)
            .chip(&SECRET)
            .public_sec1();
        let after = SoftTpm::start(&program, &state.0)
            .chip(&SECRET)
            .public_sec1();
        let other = SoftTpm::start(&program, &other_state.0)
            .chip(&SECRET)
            .public_sec1();
        assert_eq!(before, after);
        assert_ne!(before, other);
    }

    #[test]
    fn the_tpm_without_the_secret_does_not_sign_as_the_device() {
        let Some(program) = swtpm() else { return };
        let state = Folder::new();
        let tpm = SoftTpm::start(&program, &state.0);
        let mut chip = tpm.chip(&SECRET);
        let public = chip.public_sec1();

        // Whoever finds the key loaded still needs its password
        for wrong in [[0; 32], password(&[0; SECRET_LEN])] {
            let right = std::mem::replace(&mut chip.password, wrong);
            assert!(chip.sign(b"message").is_err());
            chip.password = right;
        }
        let signature = chip.sign(b"message").unwrap();
        assert!(verify_sec1(&public, b"message", &signature));
        drop(chip);

        // Whoever has the TPM make the key anew, with a password they know,
        // gets another key without the secret
        let other = tpm.chip(&[0; SECRET_LEN]);
        assert_ne!(other.public_sec1(), public);
        let signature = other.sign(b"message").unwrap();
        assert!(!verify_sec1(&public, b"message", &signature));
    }

    #[test]
    fn only_a_missing_device_is_surely_no_tpm() {
        let folder = Folder::new();
        let missing = folder.0.join("tpmrm0");
        let secret = folder.0.join("secret");
        assert!(matches!(
            TpmChip::open_at(missing.to_str().unwrap(), &secret, |_| true),
            Ok(None)
        ));
        // A folder can't be opened for writing, whoever asks
        assert!(TpmChip::open_at(folder.0.to_str().unwrap(), &secret, |_| true).is_err());
        assert!(!secret.exists(), "no secret without a TPM");
    }

    /// Plays one answer, in pieces of `step` bytes.
    struct Scripted {
        answer: Vec<u8>,
        step: usize,
    }

    impl Read for Scripted {
        fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
            let n = self.step.min(self.answer.len()).min(buf.len());
            buf[..n].copy_from_slice(&self.answer[..n]);
            self.answer.drain(..n);
            Ok(n)
        }
    }

    impl Write for Scripted {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            Ok(buf.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    fn answer(size: u32, code: u32, body: &[u8]) -> Vec<u8> {
        let mut out = Vec::new();
        put_u16(&mut out, TPM_ST_SESSIONS);
        put_u32(&mut out, size);
        put_u32(&mut out, code);
        out.extend_from_slice(body);
        out
    }

    #[test]
    fn answers_are_read_whole_and_bad_ones_refused() {
        let ask = |answer: Vec<u8>, step| run(&mut Scripted { answer, step }, b"command");
        assert_eq!(ask(answer(13, 0, b"abc"), 4), Ok(b"abc".to_vec()));
        // TPM_RC_LOCKOUT
        assert_eq!(
            ask(answer(10, 0x921, b""), 4096),
            Err("TPM error 0x921".into())
        );
        assert!(ask(answer(14, 0, b"abc"), 4096).is_err());
        assert!(ask(answer(12, 0, b"abc"), 4096).is_err());
        assert!(ask(answer(u32::MAX, 0, b"abc"), 4096).is_err());
        // An answer that ends early inside
        assert!(read_created_key(&[0x80, 0, 0, 0, 0, 0, 0, 9, 0, 200, 0]).is_none());
        assert!(read_signature(&[0, 0, 0, 4, 0, 0x18, 0, 0x0B, 0, 32, 1]).is_none());
        // Short numbers get their zeros back, long ones are refused
        assert_eq!(coordinate(&[5]).unwrap()[30..], [0, 5]);
        assert!(coordinate(&[1; 33]).is_none());
    }
}
