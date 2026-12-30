//! Disk space per user on Linux with the file system's own user quotas,
//! set through quotactl(2) (no quota tools needed). A file system that
//! counts each user's use (the ext4 quota feature, or the usrquota mount
//! option) but doesn't hold the limits gets them held (Q_QUOTAON, no
//! remount) and lets go again when the rule goes. NeoDesk doesn't turn
//! counting on: that needs a remount or a file system check. A home on a
//! file system without it keeps no limit and the report says so.

use std::{collections::BTreeMap, ffi::CString, fs, os::unix::fs::MetadataExt};

use super::sys;
use crate::resource_control::{
    disk_quota::{self, Saved, Step, User},
    Outcome, COMPLIANT, NONCOMPLIANT, PARTIAL, UNSUPPORTED,
};

const USRQUOTA: i32 = 0;
const Q_QUOTAON: i32 = 0x800002;
const Q_QUOTAOFF: i32 = 0x800003;
const Q_GETINFO: i32 = 0x800005;
/// Q_XGETQSTATV, the quota state (counted, held) of any file system
const Q_XGETQSTATV: i32 = 0x5808;
/// fs_quota_statv's qs_flags: user quotas held (enforced)
const FS_QUOTA_UDQ_ENFD: u16 = 2;
const Q_GETQUOTA: i32 = 0x800007;
const Q_SETQUOTA: i32 = 0x800008;
/// if_dqblk's dqb_valid for the block limits
const QIF_BLIMITS: u32 = 1;
/// The limits count in blocks of 1 KiB
const BLOCK: u64 = 1024;

#[repr(C)]
#[derive(Default)]
struct DqBlk {
    bhardlimit: u64,
    bsoftlimit: u64,
    curspace: u64,
    ihardlimit: u64,
    isoftlimit: u64,
    curinodes: u64,
    btime: u64,
    itime: u64,
    valid: u32,
}

#[repr(C)]
#[derive(Default)]
struct DqInfo {
    bgrace: u64,
    igrace: u64,
    flags: u32,
    valid: u32,
}

#[repr(C)]
#[derive(Default)]
struct QFileStatV {
    ino: u64,
    nblks: u64,
    nextents: u32,
    pad: u32,
}

#[repr(C)]
#[derive(Default)]
struct QuotaStatV {
    version: i8,
    pad1: u8,
    flags: u16,
    incoredqs: u32,
    uquota: QFileStatV,
    gquota: QFileStatV,
    pquota: QFileStatV,
    btimelimit: i32,
    itimelimit: i32,
    rtbtimelimit: i32,
    bwarnlimit: u16,
    iwarnlimit: u16,
    rtbwarnlimit: u16,
    pad3: u16,
    pad4: u32,
    pad2: [u64; 7],
}

extern "C" {
    fn quotactl(
        cmd: i32,
        special: *const hbb_common::libc::c_char,
        id: i32,
        addr: *mut hbb_common::libc::c_char,
    ) -> i32;
}

fn qcmd(cmd: i32) -> i32 {
    ((cmd as u32) << 8 | USRQUOTA as u32) as i32
}

fn call(
    cmd: i32,
    special: &CString,
    id: u32,
    addr: *mut hbb_common::libc::c_char,
) -> Result<(), String> {
    if unsafe { quotactl(qcmd(cmd), special.as_ptr(), id as i32, addr) } != 0 {
        return Err(std::io::Error::last_os_error().to_string());
    }
    Ok(())
}

fn quotas_on(special: &CString) -> bool {
    let mut info = DqInfo::default();
    call(Q_GETINFO, special, 0, (&mut info as *mut DqInfo).cast()).is_ok()
}

/// Whether the file system holds the user limits, not only counts use.
fn enforced(special: &CString) -> bool {
    let mut state = QuotaStatV {
        version: 1,
        ..QuotaStatV::default()
    };
    call(
        Q_XGETQSTATV,
        special,
        0,
        (&mut state as *mut QuotaStatV).cast(),
    )
    .is_ok()
        && state.flags & FS_QUOTA_UDQ_ENFD != 0
}

/// The file systems where NeoDesk turned holding the limits on, by
/// device; their limits go off again with the rule.
fn enforced_path() -> std::path::PathBuf {
    hbb_common::config::Config::file().with_file_name("resource-disk-quota-enforced.txt")
}

fn get(special: &CString, uid: u32) -> Result<User, String> {
    let mut blk = DqBlk::default();
    call(Q_GETQUOTA, special, uid, (&mut blk as *mut DqBlk).cast())?;
    let limit = |blocks: u64| (blocks > 0).then(|| blocks * BLOCK);
    Ok(User {
        id: uid.to_string(),
        used: blk.curspace,
        hard: limit(blk.bhardlimit),
        soft: limit(blk.bsoftlimit),
    })
}

/// The rule's limit as every file system stores it unchanged: ext4 rounds
/// up to 1 KiB, XFS to its own block of up to 64 KiB.
fn stored(bytes: u64) -> u64 {
    const LARGEST_BLOCK: u64 = 64 * 1024;
    bytes.div_ceil(LARGEST_BLOCK) * LARGEST_BLOCK
}

/// The changes of earlier runs. Up to 1.7.2 they have the limit as the rule
/// says it, and may have the same limit as the file system gives it back for
/// the one before: NeoDesk doesn't know what that user had, so it is none.
fn parse_saved(text: &str) -> Saved {
    let mut saved = disk_quota::parse_saved(text);
    for change in saved.values_mut() {
        if change.hard.is_some_and(|hard| hard != change.set && reads_back_as(change.set, hard)) {
            change.hard = None;
        }
    }
    saved
}

/// Only earlier versions saved an unaligned request. Round that request
/// forward to a possible file system block, never the administrator's limit.
fn reads_back_as(requested: u64, hard: u64) -> bool {
    (0..=6).any(|shift| {
        let block = BLOCK << shift;
        requested.div_ceil(block).checked_mul(block) == Some(hard)
    })
}

fn known_again(user: &User, saved: &mut Saved) {
    if let (Some(change), Some(hard)) = (saved.get_mut(&user.id), user.hard) {
        if reads_back_as(change.set, hard) {
            change.set = hard;
        }
    }
}

fn set(special: &CString, uid: u32, hard: Option<u64>, soft: Option<u64>) -> Result<(), String> {
    let blocks = |bytes: Option<u64>| bytes.map_or(0, |bytes| bytes.div_ceil(BLOCK));
    let mut blk = DqBlk {
        bhardlimit: blocks(hard),
        bsoftlimit: blocks(soft),
        valid: QIF_BLIMITS,
        ..DqBlk::default()
    };
    call(Q_SETQUOTA, special, uid, (&mut blk as *mut DqBlk).cast())
}

fn saved_path() -> std::path::PathBuf {
    hbb_common::config::Config::file().with_file_name("resource-disk-quota.tsv")
}

pub fn apply(limit: Option<u64>) -> Outcome {
    let mut saved = parse_saved(&fs::read_to_string(saved_path()).unwrap_or_default());
    let mut ours: Vec<String> = fs::read_to_string(enforced_path())
        .unwrap_or_default()
        .lines()
        .map(str::to_owned)
        .filter(|line| !line.is_empty())
        .collect();
    if limit.is_none() && saved.is_empty() && ours.is_empty() {
        return Outcome::new(COMPLIANT, "");
    }
    // The people's accounts, by the file system their home is on
    let mut by_fs: BTreeMap<u64, Vec<u32>> = BTreeMap::new();
    for account in sys::local_accounts() {
        if let Ok(meta) = fs::metadata(&account.home) {
            by_fs.entry(meta.dev()).or_default().push(account.uid);
        }
    }
    let mut users = Vec::new();
    let mut device_of = BTreeMap::new();
    let mut without_quotas = 0;
    for (dev, uids) in by_fs {
        let major = ((dev >> 8) & 0xfff) | ((dev >> 32) & !0xfff);
        let minor = (dev & 0xff) | ((dev >> 12) & !0xff);
        let Ok(special) = CString::new(format!("/dev/block/{major}:{minor}")) else {
            continue;
        };
        if !quotas_on(&special) {
            without_quotas += uids.len();
            continue;
        }
        if limit.is_some() && !enforced(&special) {
            // Counted but not held: hold them, and remember it
            let id = format!("{major}:{minor}");
            if call(Q_QUOTAON, &special, 4, std::ptr::null_mut()).is_ok() && enforced(&special) {
                if !ours.contains(&id) {
                    ours.push(id);
                }
            } else {
                without_quotas += uids.len();
                continue;
            }
        }
        for uid in uids {
            match get(&special, uid) {
                Ok(user) => {
                    device_of.insert(user.id.clone(), (special.clone(), uid));
                    known_again(&user, &mut saved);
                    users.push(user);
                }
                Err(_) => without_quotas += 1,
            }
        }
    }
    let (steps, mut keep, too_full) = disk_quota::plan(&users, limit.map(stored), &saved, false);
    let mut failed = None;
    for step in &steps {
        let (id, hard, soft) = match step {
            Step::Limit { id, hard, soft } => (id, Some(*hard), *soft),
            Step::Restore { id, hard, soft } => (id, *hard, *soft),
        };
        if let Some((special, uid)) = device_of.get(id) {
            if let Err(err) = set(special, *uid, hard, soft) {
                failed = Some(err);
                // Nothing changed for this user, so the record doesn't either
                match saved.get(id) {
                    Some(change) => keep.insert(id.clone(), change.clone()),
                    None => keep.remove(id),
                };
            }
        }
    }
    let saved_text = disk_quota::saved_text(&keep);
    let written = if keep.is_empty() {
        match fs::remove_file(saved_path()) {
            Err(err) if err.kind() != std::io::ErrorKind::NotFound => Err(err),
            _ => Ok(()),
        }
    } else {
        saved_path()
            .parent()
            .map_or(Ok(()), fs::create_dir_all)
            .and_then(|_| fs::write(saved_path(), saved_text))
    };
    // Without the rule the file systems stop holding limits again where
    // NeoDesk made them
    let mut written = written.map_err(|err| err.to_string());
    if limit.is_none() {
        for id in ours.drain(..) {
            if let Ok(special) = CString::new(format!("/dev/block/{id}")) {
                let _ = call(Q_QUOTAOFF, &special, 0, std::ptr::null_mut());
            }
        }
    }
    let text: String = ours.iter().map(|id| format!("{id}\n")).collect();
    let kept = if text.is_empty() {
        match fs::remove_file(enforced_path()) {
            Err(err) if err.kind() != std::io::ErrorKind::NotFound => Err(err.to_string()),
            _ => Ok(()),
        }
    } else {
        fs::write(enforced_path(), text).map_err(|err| err.to_string())
    };
    written = written.and(kept);
    if let Some(err) = failed.or_else(|| written.err()) {
        return Outcome::new(
            NONCOMPLIANT,
            format!(
                "Could not {} the disk space limits: {err}",
                if limit.is_some() { "set" } else { "lift" }
            ),
        );
    }
    let Some(limit) = limit else {
        return Outcome::new(COMPLIANT, "");
    };
    if users.is_empty() {
        return Outcome::new(
            UNSUPPORTED,
            "The users' homes are on a file system without user quotas (usrquota), which NeoDesk doesn't turn on",
        );
    }
    let limited = keep.len();
    let mut detail = disk_quota::detail(limit, limited, too_full, "file system quotas");
    if without_quotas > 0 {
        detail.push_str(&format!(
            ". {} on a file system without user quotas",
            if without_quotas == 1 {
                "1 home is".to_owned()
            } else {
                format!("{without_quotas} homes are")
            }
        ));
    }
    Outcome::new(
        if without_quotas > 0 || too_full > 0 {
            PARTIAL
        } else {
            COMPLIANT
        },
        detail,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lifting_a_quota_keeps_an_administrators_change_of_one_kib() {
        let limit = stored(5_000_000_000);
        let user = User { id: "1000".into(), used: 0, hard: Some(limit - BLOCK), soft: None };
        for set in [limit, 5_000_000_000] {
            let mut saved = parse_saved(&format!("1000\t-\t-\t{set}\n"));
            known_again(&user, &mut saved);
            assert!(disk_quota::plan(&[user.clone()], None, &saved, false).0.is_empty());
        }
    }

    #[test]
    fn an_odd_limit_is_known_again_and_the_one_before_comes_back() {
        let limit = 5_000_000_000;
        let user = |hard| User {
            id: "1000".into(),
            used: 0,
            hard,
            soft: None,
        };
        let before = Some(50 * BLOCK * BLOCK * BLOCK);
        let restored = |hard| {
            vec![Step::Restore {
                id: "1000".into(),
                hard,
                soft: None,
            }]
        };
        let (_, saved, _) =
            disk_quota::plan(&[user(before)], Some(stored(limit)), &Saved::new(), false);
        let saved = parse_saved(&disk_quota::saved_text(&saved));
        // ext4 gives whole KiB back, XFS whole blocks
        for block in [1024, 4096, 65536] {
            let now = [user(Some(stored(limit).div_ceil(block) * block))];
            let (steps, saved, _) = disk_quota::plan(&now, Some(stored(limit)), &saved, false);
            assert!(steps.is_empty(), "{block}: {steps:?}");
            assert_eq!(
                disk_quota::plan(&now, None, &saved, false).0,
                restored(before)
            );
        }

        // Set by an earlier version, on ext4 and on XFS: saved after its
        // first and its second run
        for (set, read) in [
            (limit, 5_000_000_512_u64),
            (limit, 5_000_003_584),
            (10_000_000_000, 10_000_003_072),
        ] {
            for (hard, back) in [("53687091200".to_owned(), before), (read.to_string(), None)] {
                let mut saved = parse_saved(&format!("1000\t{hard}\t-\t{set}\n"));
                let now = [user(Some(read))];
                known_again(&now[0], &mut saved);
                assert_eq!(
                    disk_quota::plan(&now, None, &saved, false).0,
                    restored(back)
                );
            }
        }
        // The same limit as the rule's, there before it
        let same = parse_saved("1000\t10000000000\t-\t10000000000\n");
        assert_eq!(same["1000"].hard, Some(10_000_000_000));
    }
}
