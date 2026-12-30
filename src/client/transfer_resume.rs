//! A file number belongs to one particular listing of the folder. Both
//! computers list it again when restoring a transfer.
use hbb_common::{
    config::TransferSerde,
    fs::{TransferJob, TransferJobMeta},
    message_proto::FileEntry,
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

const MAX_SAVED_NOT_DONE: usize = 256;

type Listing = [u8; 32];

#[cfg(test)]
thread_local! {
    /// How often this thread hashed a whole folder.
    pub(super) static LISTINGS_HASHED: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

fn listing(files: &[FileEntry]) -> Listing {
    #[cfg(test)]
    LISTINGS_HASHED.with(|n| n.set(n.get() + 1));
    let mut hash = Sha256::new();
    for file in files {
        hash.update((file.name.len() as u64).to_le_bytes());
        hash.update(file.name.as_bytes());
        hash.update(file.size.to_le_bytes());
        hash.update(file.modified_time.to_le_bytes());
    }
    hash.finalize().into()
}

#[derive(Serialize, Deserialize)]
struct SavedJob {
    #[serde(flatten)]
    meta: TransferJobMeta,
    listing: Option<Listing>,
    /// Files strictly below this index already finished in a prior attempt
    /// (except those in `not_done`), so an identical renamed copy on the
    /// receiving side can be skipped without prompting again.
    #[serde(
        default,
        alias = "sent_below",
        skip_serializing_if = "Option::is_none"
    )]
    done_below: Option<i32>,
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    not_done: BTreeSet<i32>,
}

#[derive(Clone)]
struct LoadedJob {
    listing: Option<Listing>,
    done_below: i32,
    not_done: BTreeSet<i32>,
}

#[derive(Default)]
struct UploadProgress {
    /// Earliest file that sent blocks whose rename on the peer is not proven yet.
    unfinalized: Option<i32>,
    /// Last file that sent blocks in this attempt.
    sending: Option<i32>,
    /// Peer's current `write_job.file_num()` while it still matches the next
    /// digest; `None` once any file in this attempt starts writing blocks.
    peer_resume_at: Option<i32>,
    /// Files below this index already finished sending in a prior attempt.
    done_below: i32,
    /// Files below `done_below` that were skipped or not finished and must be retried.
    not_done: BTreeSet<i32>,
}

#[derive(Clone, Default)]
struct DownloadSkip {
    listing: Option<Listing>,
    done_below: i32,
    not_done: BTreeSet<i32>,
}

type JobKey = (String, String, bool, bool, i32);

fn key(meta: TransferJobMeta) -> JobKey {
    (
        meta.remote,
        meta.to,
        meta.is_remote,
        meta.show_hidden,
        meta.file_num,
    )
}

/// What `Resumes::save_state` needs of a job, cheap enough to take before every
/// block: the job itself is gone once it ended.
pub(super) struct JobState {
    pub meta: TransferJobMeta,
    failed: bool,
    listing: Option<Listing>,
}

#[derive(Default)]
pub(super) struct Resumes {
    // Hashing a large folder takes long, and a job's files stay the same while
    // it runs. `restore` and `accepts` start over, as they see a new list.
    hashed: RefCell<HashMap<i32, Listing>>,
    listings: HashMap<JobKey, Option<LoadedJob>>,
    // A second disconnect can happen before the download's list arrives.
    pending: HashMap<i32, Listing>,
    // Downloads whose auto-skip range waits for `FileResponse::Dir` to confirm
    // the folder listing is unchanged.
    pending_download_skip: HashMap<i32, DownloadSkip>,
    // Verified auto-skip ranges for resumed downloads after a rewind.
    downloads: HashMap<i32, DownloadSkip>,
    // Done may already be on the wire when we cancel a changed folder.
    rejected: HashSet<i32>,
    // Earliest file of a download whose rename failed.
    save_errors: HashMap<i32, i32>,
    // Per-upload tracking so cuts before a file is renamed never lose it and
    // non-zero resume offsets are only sent when the peer can apply them.
    uploads: HashMap<i32, UploadProgress>,
    // Uploads whose final Done went out on the wire while the peer has not yet
    // confirmed saving the last file.
    awaiting_upload_done: BTreeMap<i32, String>,
}

impl Resumes {
    pub fn note_upload_progress(
        &mut self,
        id: i32,
        before_file: i32,
        after_file: i32,
        sent_bytes: bool,
    ) {
        if !sent_bytes && after_file <= before_file {
            return;
        }
        let progress = self.uploads.entry(id).or_default();
        if progress.unfinalized.is_none() {
            progress.unfinalized = Some(before_file);
        }
        progress.sending = Some(before_file);
        // Once blocks go out for a file, the peer's write job stays on that
        // file until a later file's block arrives, so later files cannot seek.
        progress.peer_resume_at = None;
    }

    pub fn note_upload_peer_reply(&mut self, id: i32, file_num: i32) {
        let Some(progress) = self.uploads.get_mut(&id) else {
            return;
        };
        // Peer processes TCP messages in order: replying to `file_num` proves
        // every block of `sending < file_num` arrived and finalized any earlier
        // unfinalized file.
        if let (Some(unfinalized), Some(sending)) = (progress.unfinalized, progress.sending) {
            if sending > unfinalized && file_num > sending {
                progress.unfinalized = Some(sending);
            }
        }
    }

    pub fn note_upload_confirm(&mut self, id: i32, file_num: i32, skipped: bool) {
        let Some(progress) = self.uploads.get_mut(&id) else {
            return;
        };
        if skipped && progress.peer_resume_at == Some(file_num) {
            progress.peer_resume_at = Some(file_num + 1);
        } else {
            progress.peer_resume_at = None;
        }
    }

    pub fn can_resume_upload_at(&self, id: i32, file_num: i32) -> bool {
        self.uploads
            .get(&id)
            .is_some_and(|p| p.peer_resume_at == Some(file_num))
    }

    pub fn note_save_error(&mut self, id: i32, file_num: i32) {
        self.save_errors
            .entry(id)
            .and_modify(|first| *first = (*first).min(file_num))
            .or_insert(file_num);
    }

    pub fn can_auto_skip_upload(&self, id: i32, file_num: i32) -> bool {
        self.uploads
            .get(&id)
            .is_some_and(|p| file_num < p.done_below && !p.not_done.contains(&file_num))
    }

    pub fn can_auto_skip_download(&self, id: i32, file_num: i32) -> bool {
        self.downloads
            .get(&id)
            .is_some_and(|d| file_num < d.done_below && !d.not_done.contains(&file_num))
    }

    fn hashed(&self, job: &TransferJob) -> Listing {
        *self
            .hashed
            .borrow_mut()
            .entry(job.id())
            .or_insert_with(|| listing(job.files()))
    }

    pub fn forget_listing(&mut self, id: i32) {
        self.hashed.get_mut().remove(&id);
    }

    pub fn state(&self, job: &TransferJob) -> JobState {
        let listing = self
            .pending
            .get(&job.id())
            .copied()
            .or_else(|| {
                self.pending_download_skip
                    .get(&job.id())
                    .and_then(|d| d.listing)
            })
            .or_else(|| {
                job.files()
                    .first()
                    .filter(|f| !f.name.is_empty())
                    .map(|_| self.hashed(job))
            });
        JobState {
            meta: job.gen_meta(),
            failed: !job.job_skipped() && job.job_error().is_some(),
            listing,
        }
    }

    pub fn save(&self, job: &TransferJob, skipped: Option<&BTreeSet<i32>>) -> String {
        self.save_state(self.state(job), skipped)
    }

    pub fn save_state(&self, state: JobState, skipped: Option<&BTreeSet<i32>>) -> String {
        let JobState {
            mut meta,
            failed,
            listing,
        } = state;
        let id = meta.id;
        let first_skipped = skipped.and_then(|s| s.first().copied());
        let first_failed = self
            .save_errors
            .get(&id)
            .copied()
            .or_else(|| failed.then_some(0));
        let retry_from = match (first_skipped, first_failed) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        };
        let (prior_done, prior_not_done): (i32, Option<&BTreeSet<i32>>) = if !meta.is_remote {
            self.uploads
                .get(&id)
                .map_or((0, None), |p| (p.done_below, Some(&p.not_done)))
        } else if let Some(d) = self.downloads.get(&id) {
            (d.done_below, Some(&d.not_done))
        } else if let Some(d) = self.pending_download_skip.get(&id) {
            (d.done_below, Some(&d.not_done))
        } else {
            (0, None)
        };
        let done_below_val = meta.file_num.max(prior_done);
        if !meta.is_remote {
            if let Some(unfinalized) = self.uploads.get(&id).and_then(|p| p.unfinalized) {
                meta.file_num = meta.file_num.min(unfinalized);
            }
        }
        if let Some(first) = retry_from {
            // Retry unreadable files as well as any earlier failed rename.
            meta.file_num = meta.file_num.min(first);
        }
        let mut not_done = BTreeSet::new();
        if let Some(prev) = prior_not_done {
            not_done.extend(prev.iter().copied());
        }
        if let Some(s) = skipped {
            not_done.extend(s.iter().copied());
        }
        if let Some(f) = first_failed {
            not_done.insert(f);
        }
        not_done.retain(|&n| n >= meta.file_num && n < done_below_val);
        let done_below = if done_below_val > meta.file_num && not_done.len() <= MAX_SAVED_NOT_DONE {
            Some(done_below_val)
        } else {
            not_done.clear();
            None
        };
        serde_json::to_string(&SavedJob {
            meta,
            listing,
            done_below,
            not_done,
        })
        .unwrap_or_default()
    }

    pub fn load(&mut self, saved: &TransferSerde) {
        self.listings.clear();
        // Manual resumes can have new ids. Only trust unambiguous positions.
        for json in saved.read_jobs.iter().chain(&saved.write_jobs) {
            if let Ok(job) = serde_json::from_str::<SavedJob>(json) {
                let loaded = LoadedJob {
                    listing: job.listing,
                    done_below: job.done_below.unwrap_or(0),
                    not_done: job.not_done,
                };
                self.listings
                    .entry(key(job.meta))
                    .and_modify(|v| *v = None)
                    .or_insert(Some(loaded));
            }
        }
    }

    pub fn restore(&mut self, job: &mut TransferJob) -> bool {
        self.forget_listing(job.id());
        let loaded = self.listings.get(&key(job.gen_meta())).cloned().flatten();
        // Starting from the first file skips nothing even if the folder changed.
        if job.file_num <= 0 {
            if !job.is_remote {
                let same_listing = loaded.as_ref().is_some_and(|l| {
                    l.listing
                        .map_or(true, |expected| self.hashed(job) == expected)
                });
                let (done_below, not_done) = if same_listing {
                    loaded.map_or((0, BTreeSet::new()), |l| (l.done_below, l.not_done))
                } else {
                    (0, BTreeSet::new())
                };
                self.uploads.insert(
                    job.id(),
                    UploadProgress {
                        peer_resume_at: Some(job.file_num),
                        done_below,
                        not_done,
                        ..Default::default()
                    },
                );
            } else if let Some(l) = loaded {
                if l.done_below > 0 && l.listing.is_some() {
                    self.pending_download_skip.insert(
                        job.id(),
                        DownloadSkip {
                            listing: l.listing,
                            done_below: l.done_below,
                            not_done: l.not_done,
                        },
                    );
                }
            }
            return true;
        }
        let Some(LoadedJob {
            listing: Some(expected),
            done_below,
            not_done,
        }) = loaded
        else {
            // Older versions saved only an index. Keep the per-file checks.
            job.file_num = 0;
            if !job.is_remote {
                self.uploads.insert(
                    job.id(),
                    UploadProgress {
                        peer_resume_at: Some(0),
                        ..Default::default()
                    },
                );
            }
            return true;
        };
        if job.is_remote {
            self.pending.insert(job.id(), expected);
            if done_below > job.file_num {
                self.pending_download_skip.insert(
                    job.id(),
                    DownloadSkip {
                        listing: Some(expected),
                        done_below,
                        not_done,
                    },
                );
            }
            true
        } else if self.hashed(job) == expected {
            self.uploads.insert(
                job.id(),
                UploadProgress {
                    peer_resume_at: Some(job.file_num),
                    done_below,
                    not_done,
                    ..Default::default()
                },
            );
            true
        } else {
            false
        }
    }

    pub fn accepts(&mut self, id: i32, files: &[FileEntry]) -> bool {
        let actual = listing(files);
        if let Some(expected) = self.pending.remove(&id) {
            if actual != expected {
                self.pending_download_skip.remove(&id);
                self.rejected.insert(id);
                return false;
            }
        }
        if let Some(skip) = self.pending_download_skip.remove(&id) {
            if skip.listing == Some(actual) {
                self.downloads.insert(id, skip);
            }
        }
        self.hashed.get_mut().insert(id, actual);
        true
    }

    pub fn note_upload_awaiting_done(&mut self, id: i32, saved: String) {
        self.awaiting_upload_done.insert(id, saved);
    }

    pub fn awaiting_upload_done(&self) -> impl Iterator<Item = &String> {
        self.awaiting_upload_done.values()
    }

    pub fn finish(&mut self, id: i32) -> bool {
        self.forget_listing(id);
        self.pending.remove(&id);
        self.pending_download_skip.remove(&id);
        self.downloads.remove(&id);
        self.save_errors.remove(&id);
        self.uploads.remove(&id);
        self.awaiting_upload_done.remove(&id);
        !self.rejected.remove(&id)
    }
}

pub(super) fn changed_folder() -> String {
    crate::lang::translate("nd-transfer-folder-changed".into())
}

#[cfg(test)]
mod tests {
    use super::*;
    use hbb_common::fs::{DataSource, JobType};

    fn download(id: i32) -> TransferJob {
        TransferJob::new_write(
            id,
            JobType::Generic,
            "source".into(),
            DataSource::default(),
            1,
            true,
            true,
            true,
        )
    }

    fn entry(name: &str) -> FileEntry {
        FileEntry {
            name: name.into(),
            size: 12,
            modified_time: 34,
            ..Default::default()
        }
    }

    #[test]
    fn a_disappearing_hidden_file_cannot_turn_a_partial_download_into_done() {
        let files = vec![entry(".temp"), entry("movie")];
        let mut resume = Resumes::default();
        let old = download(1).with_files(files.clone()).unwrap();
        let mut saved = TransferSerde::default();
        saved.write_jobs.push(resume.save(&old, None));
        resume.load(&saved);
        let mut paused = download(2);
        assert!(resume.restore(&mut paused));
        saved.write_jobs[0] = resume.save(&paused, None);
        let mut next = Resumes::default();
        next.load(&saved);
        assert!(next.restore(&mut download(3)));
        assert!(!next.accepts(3, &files[1..]));
        assert!(!next.finish(3));
        assert!(next.restore(&mut download(4)));
        assert!(next.accepts(4, &files));
        assert!(next.finish(4));
    }

    #[test]
    fn a_reconnected_job_retries_the_first_unreadable_file() {
        let resume = Resumes::default();
        let mut skipped = crate::client::skipped_files::SkippedFiles::default();
        let job = download(1)
            .with_files(vec![entry(".temp"), entry("movie")])
            .unwrap();
        skipped.note(1, 0, ".temp".into(), "in use".into());
        let saved = |files: &crate::client::skipped_files::SkippedFiles| {
            serde_json::from_str::<SavedJob>(&resume.save(&job, files.nums(1)))
                .unwrap()
                .meta
                .file_num
        };
        assert_eq!(saved(&skipped), 0);
        assert_eq!(
            saved(&Default::default()),
            1,
            "a successful retry clears the failure"
        );
    }

    #[test]
    fn a_reconnected_job_retries_an_earlier_failed_rename() {
        let mut resume = Resumes::default();
        let mut skipped = crate::client::skipped_files::SkippedFiles::default();
        let mut job = download(1)
            .with_files(vec![entry("a"), entry("b"), entry("c")])
            .unwrap();
        job.file_num = 2;
        resume.note_save_error(1, 1);
        let saved_num = |r: &Resumes, s: &crate::client::skipped_files::SkippedFiles| {
            serde_json::from_str::<SavedJob>(&r.save(&job, s.nums(1)))
                .unwrap()
                .meta
                .file_num
        };
        assert_eq!(saved_num(&resume, &skipped), 1);
        // Earlier skipped file wins over a later failed rename.
        skipped.note(1, 0, "a".into(), "in use".into());
        assert_eq!(saved_num(&resume, &skipped), 0);
        resume.finish(1);
        assert_eq!(saved_num(&resume, &Default::default()), 2);
    }

    #[test]
    fn an_upload_position_needs_the_same_order_names_sizes_and_times() {
        let mut old = download(1)
            .with_files(vec![entry("a"), entry("b")])
            .unwrap();
        old.is_remote = false;
        let mut resume = Resumes::default();
        let mut saved = TransferSerde::default();
        saved.read_jobs.push(resume.save(&old, None));
        resume.load(&saved);
        assert!(resume.restore(&mut old));
        assert_eq!(old.file_num, 1);
        for files in [
            vec![entry("b"), entry("a")],
            vec![entry("new"), entry("b")],
            vec![
                FileEntry {
                    size: 13,
                    ..entry("a")
                },
                entry("b"),
            ],
            vec![
                entry("a"),
                FileEntry {
                    modified_time: 35,
                    ..entry("b")
                },
            ],
        ] {
            old.set_files(files).unwrap();
            assert!(!resume.restore(&mut old));
        }
        saved.read_jobs[0] = serde_json::to_string(&old.gen_meta()).unwrap();
        resume.load(&saved);
        assert!(resume.restore(&mut old));
        assert_eq!(old.file_num, 0);
    }

    #[test]
    fn restarting_from_the_first_file_succeeds_even_if_the_folder_changed() {
        let files = vec![entry(".temp"), entry("movie")];
        let mut resume = Resumes::default();
        let mut old = download(1).with_files(files.clone()).unwrap();
        old.file_num = 0;
        let mut saved = TransferSerde::default();
        saved.write_jobs.push(resume.save(&old, None));
        resume.load(&saved);

        let mut dl = download(2);
        dl.file_num = 0;
        assert!(resume.restore(&mut dl));
        assert!(resume.accepts(2, &files[1..]));
        assert!(resume.finish(2));

        let mut up = download(3).with_files(files[1..].to_vec()).unwrap();
        up.is_remote = false;
        up.file_num = 0;
        assert!(resume.restore(&mut up));
    }
}
