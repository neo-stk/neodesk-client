//! The file helper on Linux: started dropped to the shell account (its
//! supplementary groups, gid and uid set in the child before it runs), on
//! one end of a socket pair as its standard input.

use std::{
    ffi::CString,
    os::unix::process::CommandExt,
    process::{Child, Command},
};

use hbb_common::{anyhow::anyhow, bail, log, tokio::net::UnixStream, ResultType};
use nix::unistd::{Gid, Uid, User};

use crate::ipc::ConnectionTmpl;

/// The account the helper starts as, read before the fork.
struct Account {
    #[allow(dead_code)]
    name: CString,
    uid: Uid,
    gid: Gid,
    groups: Vec<Gid>,
    home: std::path::PathBuf,
}

fn account(user: &str) -> ResultType<Account> {
    let found = User::from_name(user)
        .map_err(|e| anyhow!("can't look up the account {user}: {e}"))?
        .ok_or_else(|| anyhow!("the account {user} doesn't exist on this computer"))?;
    let name = CString::new(found.name.clone())?;
    let groups = nix::unistd::getgrouplist(&name, found.gid)
        .map_err(|e| anyhow!("can't read the groups of {user}: {e}"))?;
    Ok(Account { name, uid: found.uid, gid: found.gid, groups, home: found.dir })
}

/// Makes `cmd` start as the account: in the child, between fork and exec,
/// its supplementary groups, then gid, then uid, with only system calls on
/// values read before the fork. The child refuses to run when the drop did
/// not hold or root could be taken back.
fn drop_to(cmd: &mut Command, acct: &Account) {
    let (uid, gid, groups) = (acct.uid, acct.gid, acct.groups.clone());
    unsafe {
        cmd.pre_exec(move || {
            nix::unistd::setgroups(&groups).map_err(std::io::Error::from)?;
            nix::unistd::setgid(gid).map_err(std::io::Error::from)?;
            nix::unistd::setuid(uid).map_err(std::io::Error::from)?;
            if Uid::current() != uid || Uid::effective() != uid || Gid::effective() != gid {
                return Err(std::io::Error::new(std::io::ErrorKind::PermissionDenied, "did not drop"));
            }
            if !uid.is_root() && nix::unistd::setuid(Uid::from_raw(0)).is_ok() {
                return Err(std::io::Error::new(std::io::ErrorKind::PermissionDenied, "could go back to root"));
            }
            Ok(())
        });
    }
}

/// Starts the helper as `user`, with one end of a socket pair as its
/// standard input; the other end, framed as an IPC connection, comes back.
pub fn spawn(user: &str, conn_id: i32) -> ResultType<(Child, ConnectionTmpl<UnixStream>)> {
    let acct = account(user)?;
    if acct.uid.is_root() && user != "root" {
        bail!("the account {user} has uid 0");
    }
    let current = Uid::current();
    if !current.is_root() && current != acct.uid {
        bail!("this service can't start a helper as {user}");
    }
    let exe = std::env::current_exe()?;
    let mut cmd = Command::new(exe);
    cmd.arg(super::ARG)
        .arg(conn_id.to_string())
        .env_clear()
        .env("HOME", &acct.home)
        .env("USER", user)
        .env("LOGNAME", user)
        .env("PATH", "/usr/local/bin:/usr/bin:/bin")
        .current_dir(if acct.home.is_dir() { acct.home.as_path() } else { std::path::Path::new("/") });
    if current.is_root() {
        drop_to(&mut cmd, &acct);
    }
    let (child, stream) =
        super::socket::start(cmd).map_err(|e| anyhow!("the file helper did not start as {user}: {e}"))?;
    log::info!("NeoDesk Headless: file helper {} runs as {user}", child.id());
    Ok((child, stream))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The helper's rights are the account's: as root, start a helper as
    /// `nobody` and check that it can't read a file only root may read and
    /// can't write into a folder only root may write, and that it reads a
    /// file the account may. Runs only as root (the client's CI runs it in
    /// a container as root; elsewhere it says so and passes).
    #[test]
    fn a_helper_has_the_rights_of_its_account_only() {
        if !Uid::current().is_root() {
            eprintln!("skipped: needs root to drop to another account");
            return;
        }
        let dir = std::env::temp_dir().join(format!("nd-file-helper-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let secret = dir.join("root-only.txt");
        std::fs::write(&secret, "secret").unwrap();
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&secret, std::fs::Permissions::from_mode(0o600)).unwrap();
        let open = dir.join("everyone.txt");
        std::fs::write(&open, "hello").unwrap();
        std::fs::set_permissions(&open, std::fs::Permissions::from_mode(0o644)).unwrap();
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o755)).unwrap();

        // A child dropped by the code spawn uses checks what it may do
        let acct = account("nobody").unwrap();
        let mut cmd = Command::new("/bin/sh");
        cmd.arg("-c").arg(format!(
            "cat {s} >/dev/null 2>&1 && echo READ_SECRET; cat {o} >/dev/null 2>&1 && echo READ_OPEN; \
             touch {d}/new.txt 2>/dev/null && echo WROTE; id -u",
            s = secret.display(),
            o = open.display(),
            d = dir.display()
        ));
        drop_to(&mut cmd, &acct);
        let out = String::from_utf8(cmd.output().unwrap().stdout).unwrap();
        let _ = std::fs::remove_dir_all(&dir);
        assert!(!out.contains("READ_SECRET"), "{out}");
        assert!(out.contains("READ_OPEN"), "{out}");
        assert!(!out.contains("WROTE"), "{out}");
        assert_eq!(out.lines().last().unwrap().trim(), acct.uid.to_string());
    }

    #[test]
    fn an_unknown_account_does_not_start_a_helper() {
        let err = spawn("no-such-account-nd", 1).err().expect("refused");
        assert!(err.to_string().contains("doesn't exist") || err.to_string().contains("can't"), "{err}");
    }
}
