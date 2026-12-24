//! Which code runs at the other end of the background service's socket. The
//! path of a program says where it lies, and anyone who may write to
//! /Applications can put another one there. What macOS itself knows of the
//! running process says more: the team that signed it, and that its code is
//! still as it was signed.
//!
//! It asks by the audit token of the process that connected, which names one run
//! of it. macOS makes the token when it is asked, not at the connection. So the
//! token is kept, and has to be the same at every message ([`same_run`]): a
//! process that turned into another program meanwhile has another one. A socket
//! can also be handed on to another process, and nothing says so. What the
//! service answers there gives nobody root's rights.
//!
//! What decides is std only, so its tests also run on their own:
//! `rustc --edition 2021 --test src/platform/macos/peer_code.rs`.

/// What macOS says of a running program (cs_blobs.h).
const VALID: u32 = 0x1;
const GET_TASK_ALLOW: u32 = 0x4;
const RUNTIME: u32 = 0x1_0000;
const DEBUGGED: u32 = 0x1000_0000;

/// What macOS knows of the code of a running process.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Code {
    pub flags: u32,
    pub team: Option<String>,
}

/// Why `peer` isn't a program of the team that signed this one, None when it
/// is. A build nobody signed (`own` without a team) has nothing to compare.
pub fn refusal(own: &Code, peer: Option<&Code>) -> Option<&'static str> {
    own.team.as_ref()?;
    let Some(peer) = peer else {
        return Some("macOS knows nothing of its code");
    };
    if peer.team != own.team {
        return Some("another team or nobody signed it");
    }
    if peer.flags & VALID == 0 {
        return Some("its code isn't as it was signed");
    }
    // With the hardened runtime nobody else puts code into it or reads its
    // memory. Without, the signature of the file says little about the run
    if own.flags & RUNTIME != 0 && peer.flags & RUNTIME == 0 {
        return Some("it runs without the hardened runtime");
    }
    if peer.flags & (GET_TASK_ALLOW | DEBUGGED) != 0 {
        return Some("a debugger may change it");
    }
    None
}

/// An audit token: numbers of the process, among them its id and its run.
pub type Token = [u32; 8];
const PID: usize = 5;
const RUN: usize = 7;

/// Whether two tokens name the same run of the same process. A process that
/// becomes another program keeps its id and gets a new run.
pub fn same_run(one: Option<Token>, other: Option<Token>) -> bool {
    matches!((one, other), (Some(one), Some(other)) if one[PID] == other[PID] && one[RUN] == other[RUN])
}

#[cfg(target_os = "macos")]
pub use system::{own, peer_refusal, peer_token};

#[cfg(target_os = "macos")]
mod system {
    use super::{refusal, Code, Token, PID};
    use hbb_common::libc::{self, c_int, c_uint, c_void};

    extern "C" {
        fn csops(pid: libc::pid_t, ops: c_uint, addr: *mut c_void, size: usize) -> c_int;
        fn csops_audittoken(
            pid: libc::pid_t,
            ops: c_uint,
            addr: *mut c_void,
            size: usize,
            token: *mut Token,
        ) -> c_int;
    }

    const OPS_STATUS: c_uint = 0;
    const OPS_TEAMID: c_uint = 14;
    // sys/un.h
    const LOCAL_PEERTOKEN: c_int = 0x006;
    // Eight bytes of kind and length, then the text and its zero
    const HEADER: usize = 8;

    fn ask(token: Option<Token>, ops: c_uint, buffer: &mut [u8]) -> bool {
        let (addr, size) = (buffer.as_mut_ptr() as *mut c_void, buffer.len());
        let done = match token {
            Some(mut token) => unsafe { csops_audittoken(token[PID] as _, ops, addr, size, &mut token) },
            None => unsafe { csops(libc::getpid(), ops, addr, size) },
        };
        done == 0
    }

    fn code_of(token: Option<Token>) -> Option<Code> {
        let mut status = [0u8; 4];
        if !ask(token, OPS_STATUS, &mut status) {
            return None;
        }
        let mut team = [0u8; 256];
        let team = ask(token, OPS_TEAMID, &mut team)
            .then(|| {
                let text = &team[HEADER..];
                let end = text.iter().position(|byte| *byte == 0)?;
                std::str::from_utf8(&text[..end]).ok().filter(|team| !team.is_empty()).map(str::to_owned)
            })
            .flatten();
        Some(Code { flags: u32::from_ne_bytes(status), team })
    }

    /// This running program.
    pub fn own() -> Code {
        code_of(None).unwrap_or_default()
    }

    /// Why the program at the other end of the socket `fd` isn't this app's.
    pub fn peer_refusal(fd: std::os::unix::io::RawFd) -> Option<&'static str> {
        lazy_static::lazy_static! {
            static ref OWN: Code = own();
        }
        refusal(&OWN, peer_token(fd).and_then(|token| code_of(Some(token))).as_ref())
    }

    /// The token of the process that connected to the socket `fd`, as it is now.
    pub fn peer_token(fd: std::os::unix::io::RawFd) -> Option<Token> {
        let mut token = Token::default();
        let mut len = std::mem::size_of::<Token>() as libc::socklen_t;
        let done = unsafe {
            libc::getsockopt(
                fd,
                libc::SOL_LOCAL,
                LOCAL_PEERTOKEN,
                &mut token as *mut _ as *mut c_void,
                &mut len,
            )
        };
        (done == 0 && len as usize == std::mem::size_of::<Token>()).then_some(token)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_process_that_becomes_another_program_is_another_run() {
        let token: Token = [501, 501, 20, 501, 20, 4711, 100_005, 9];
        assert!(same_run(Some(token), Some(token)));
        for (place, value) in [(PID, 4712), (RUN, 10)] {
            let mut other = token;
            other[place] = value;
            assert!(!same_run(Some(token), Some(other)));
        }
        assert!(!same_run(Some(token), None));
        assert!(!same_run(None, None));
    }

    #[test]
    fn only_untouched_code_of_the_same_team_passes() {
        let team = |name: &str| Some(name.to_owned());
        let own = Code { flags: VALID | RUNTIME, team: team("TEAM") };
        assert_eq!(refusal(&own, Some(&own)), None);
        for (what, peer) in [
            ("another team", Code { team: team("OTHER"), ..own.clone() }),
            ("nobody's", Code { team: None, ..own.clone() }),
            ("changed code", Code { flags: RUNTIME, ..own.clone() }),
            ("no hardened runtime", Code { flags: VALID, ..own.clone() }),
            ("a debugger", Code { flags: own.flags | DEBUGGED, ..own.clone() }),
            ("one that lets debuggers in", Code { flags: own.flags | GET_TASK_ALLOW, ..own.clone() }),
        ] {
            assert!(refusal(&own, Some(&peer)).is_some(), "{what}");
        }
        assert!(refusal(&own, None).is_some());
        // A build of one's own: nothing to compare
        let unsigned = Code { flags: VALID, team: None };
        assert_eq!(refusal(&unsigned, Some(&unsigned)), None);
        assert_eq!(refusal(&unsigned, None), None);
    }
}
